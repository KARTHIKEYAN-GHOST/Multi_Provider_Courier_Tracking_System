//! Appending events that do not come from a job's state (those are written by the database
//! triggers of migration 0073): the environment snapshot, query and retention records and the
//! privacy notices. Every append is checked against the registry and scanned for secrets first.
//!
//! An unregistered or invalid field is a programming error: in a debug build (every test, CI)
//! the append fails. In a release build the field is dropped and a `privacy.field_dropped`
//! event counts it (DAF v3 13 principle 6). A secret in any string drops the whole line and
//! leaves a `privacy.redaction_blocked` event instead (principle 9).

use serde_json::{Value, json};
use sqlx::PgConnection;

use super::privacy;
use super::registry::{is_name, registry};

/// The writers of chapter 13 §3 that this Engine has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Writer {
    Controller,
    InputHook,
    Monitor,
    Broker,
    Collector,
    Preflight,
    Retention,
}

impl Writer {
    pub fn id(self) -> &'static str {
        match self {
            Writer::Controller => "controller",
            Writer::InputHook => "input-hook",
            Writer::Monitor => "monitor",
            Writer::Broker => "broker",
            Writer::Collector => "collector",
            Writer::Preflight => "preflight",
            Writer::Retention => "retention",
        }
    }
}

/// What became of an append.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Appended {
    Written,
    /// A secret was found: the line was dropped and a `privacy.redaction_blocked` written.
    Blocked {
        rule: &'static str,
        field: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum AppendError {
    #[error("telemetry: {0}")]
    Invalid(String),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// Whether an invalid field fails the append (tests, CI) instead of being dropped and counted.
fn strict() -> bool {
    cfg!(debug_assertions)
}

/// Appends one event outside a run (registered with `"run": false`).
pub async fn append(
    conn: &mut PgConnection,
    writer: Writer,
    event_type: &str,
    data: Value,
) -> Result<Appended, AppendError> {
    let registry = registry();
    let spec = registry
        .events
        .get(event_type)
        .ok_or_else(|| AppendError::Invalid(format!("{event_type} is not registered")))?;
    if spec.run {
        return Err(AppendError::Invalid(format!(
            "{event_type} belongs to a run: the database triggers write it"
        )));
    }
    if !spec.writers.iter().any(|w| w == writer.id()) {
        return Err(AppendError::Invalid(format!(
            "{} may not write {event_type}",
            writer.id()
        )));
    }
    let Value::Object(mut data) = data else {
        return Err(AppendError::Invalid(format!(
            "{event_type}: data must be an object"
        )));
    };

    // Secrets first, in any field, registered or not: the whole line is dropped (13 principle
    // 9), whatever else is wrong with it.
    if let Some((rule, field)) = privacy::scan_value(&Value::Object(data.clone()), "data") {
        notice(
            conn,
            writer,
            "privacy.redaction_blocked",
            rule.id(),
            event_type,
            &field,
        )
        .await?;
        return Ok(Appended::Blocked {
            rule: rule.id(),
            field,
        });
    }
    // Unregistered fields: refused in tests, dropped and counted in production.
    let unregistered: Vec<String> = data
        .keys()
        .filter(|k| !spec.data.contains_key(*k))
        .cloned()
        .collect();
    if !unregistered.is_empty() {
        if strict() {
            return Err(AppendError::Invalid(format!(
                "{event_type}: unregistered fields {unregistered:?}"
            )));
        }
        for field in &unregistered {
            data.remove(field);
            notice(
                conn,
                writer,
                "privacy.field_dropped",
                "unregistered_field",
                event_type,
                field,
            )
            .await?;
        }
    }
    // A registered field with a value of the wrong kind: the line cannot be written without it.
    let problems = registry.data_problems(spec, &data);
    if !problems.is_empty() {
        if strict() {
            return Err(AppendError::Invalid(format!("{event_type}: {problems:?}")));
        }
        let field = spec
            .data
            .iter()
            .find(|(name, f)| !data.get(*name).is_some_and(|v| registry.field_ok(f, v)))
            .map_or("data", |(name, _)| name.as_str())
            .to_string();
        notice(
            conn,
            writer,
            "privacy.field_dropped",
            "invalid_value",
            event_type,
            &field,
        )
        .await?;
        return Ok(Appended::Blocked {
            rule: "invalid_value",
            field,
        });
    }
    let data = Value::Object(data);
    insert(conn, writer, event_type, &data).await?;
    Ok(Appended::Written)
}

/// A privacy notice about a line of `blocked_type`. It names the field by its path only, and
/// only when that path is itself a plain name that passes the scan.
async fn notice(
    conn: &mut PgConnection,
    writer: Writer,
    notice_type: &str,
    rule: &str,
    blocked_type: &str,
    field: &str,
) -> Result<(), AppendError> {
    let field = if is_name(field) && privacy::scan(field).is_none() {
        field
    } else {
        "unnamed-field"
    };
    let data = json!({"rule": rule, "blockedType": blocked_type, "field": field, "dropped": true});
    // The notice is built from registered labels only; checked all the same.
    let spec = &registry().events[notice_type];
    let problems = match &data {
        Value::Object(map) => registry().data_problems(spec, map),
        _ => unreachable!(),
    };
    if !problems.is_empty() || !spec.writers.iter().any(|w| w == writer.id()) {
        return Err(AppendError::Invalid(format!("{notice_type}: {problems:?}")));
    }
    insert(conn, writer, notice_type, &data).await
}

async fn insert(
    conn: &mut PgConnection,
    writer: Writer,
    event_type: &str,
    data: &Value,
) -> Result<(), AppendError> {
    sqlx::query(
        "SELECT telemetry_append(clock_timestamp(), NULL, $1, $2, NULL, NULL, NULL, NULL, $3)",
    )
    .bind(writer.id())
    .bind(event_type)
    .bind(data)
    .execute(&mut *conn)
    .await?;
    Ok(())
}
