//! DAF v3 Phase 18 (spec 09 §15): the care of everything encrypted with the master key.
//!
//! Four things are: stored logins, the hidden part of a courier's tracking address, a person's
//! answer while it waits for its worker, and an organization's webhook secret. When the Engine
//! starts, and every hour, each is opened once:
//!
//!   * one sealed with the previous master key gets its data key wrapped with the current one,
//!     so the key can be changed without anybody typing a login again;
//!   * a login that cannot be opened is marked (`unreadable_at`). It then counts as not stored:
//!     a person is told so at the start instead of after a failed run, and a platform admin
//!     gets one alert. The mark goes as soon as it can be opened again (the key was put back).
//!
//! No value is ever logged, returned or kept by this module.

use std::time::Duration;

use serde_json::json;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::crypto::{CryptoError, MasterKey, Sealed};

/// How often everything stored is opened once.
pub const EVERY: Duration = Duration::from_secs(3600);
const PAGE: i64 = 200;

#[derive(sqlx::FromRow)]
struct Row {
    kind: String,
    id: Uuid,
    /// What the value is bound to besides its own id.
    owner: Uuid,
    key_version: i32,
    wrapped_key: Vec<u8>,
    key_nonce: Vec<u8>,
    ciphertext: Vec<u8>,
    nonce: Vec<u8>,
    marked: bool,
    /// For an administrator: the courier, task or organization. Never a value.
    about: Option<String>,
}

/// What was found, by kind of value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tally {
    pub kind: &'static str,
    pub stored: u64,
    /// Sealed with the previous key and, by `care`, moved to the current one.
    pub previous_key: u64,
    pub unreadable: u64,
    /// Whose those are: the code of a courier or task, or an organization's name.
    pub unreadable_of: Vec<String>,
}

/// The kinds, in the order they are read.
const KINDS: [(&str, &str); 5] = [
    ("address", "hidden parts of tracking addresses"),
    ("answer", "answers waiting for a lookup or run"),
    ("build_answer", "answers waiting for a build"),
    ("login", "logins"),
    ("webhook", "webhook secrets"),
];

fn context(row: &Row) -> Vec<u8> {
    match row.kind.as_str() {
        "address" => super::credentials::provider_binding(row.id),
        "answer" => super::interventions::binding(row.id, row.owner),
        "build_answer" => super::interventions::build_binding(row.id, row.owner),
        "login" => super::credentials::binding(row.id, row.owner),
        _ => super::webhooks::binding(row.id),
    }
}

/// One page of everything encrypted, after `(kind, id)`.
async fn page(pool: &PgPool, after: &(String, Uuid)) -> Result<Vec<Row>, sqlx::Error> {
    sqlx::query_as(
        "SELECT * FROM (
             SELECT 'address' AS kind, id, id AS owner, tracking_url_rest_key_version AS key_version,
                    tracking_url_rest_key AS wrapped_key, tracking_url_rest_key_nonce AS key_nonce,
                    tracking_url_rest AS ciphertext, tracking_url_rest_nonce AS nonce, false AS marked,
                    code AS about
               FROM providers
              WHERE tracking_url_rest IS NOT NULL AND tracking_url_rest_key IS NOT NULL
                AND tracking_url_rest_key_nonce IS NOT NULL AND tracking_url_rest_nonce IS NOT NULL
                AND tracking_url_rest_key_version IS NOT NULL
             UNION ALL
             SELECT CASE WHEN job_id IS NOT NULL THEN 'answer' ELSE 'build_answer' END, id,
                    coalesce(job_id, repair_task_id), key_version, wrapped_key, key_nonce,
                    ciphertext, nonce, false, NULL
               FROM human_interventions
              WHERE ciphertext IS NOT NULL AND wrapped_key IS NOT NULL AND key_nonce IS NOT NULL
                AND nonce IS NOT NULL AND key_version IS NOT NULL
             UNION ALL
             -- Held ones too (held_at): they are moved to the new key like the others.
             SELECT 'login', c.id, c.provider_id, c.key_version, c.wrapped_key, c.key_nonce,
                    c.ciphertext, c.nonce, c.unreadable_at IS NOT NULL,
                    p.code || ' (' || coalesce(o.name, 'the platform') ||
                    CASE WHEN c.held_at IS NOT NULL THEN ', kept back)' ELSE ')' END
               FROM provider_credentials c
               JOIN providers p ON p.id = c.provider_id
               LEFT JOIN organizations o ON o.id = c.organization_id
              WHERE c.revoked_at IS NULL
             UNION ALL
             SELECT 'webhook', w.organization_id, w.organization_id, w.key_version, w.wrapped_key,
                    w.key_nonce, w.ciphertext, w.nonce, false, o.name
               FROM organization_webhooks w
               JOIN organizations o ON o.id = w.organization_id) v
          WHERE (v.kind, v.id) > ($1, $2) ORDER BY v.kind, v.id LIMIT $3",
    )
    .bind(&after.0)
    .bind(after.1)
    .bind(PAGE)
    .fetch_all(pool)
    .await
}

fn sealed(row: &Row) -> Result<Sealed, CryptoError> {
    Ok(Sealed {
        key_version: row.key_version,
        wrapped_key: row.wrapped_key.clone(),
        key_nonce: row
            .key_nonce
            .as_slice()
            .try_into()
            .map_err(|_| CryptoError::Decrypt)?,
        ciphertext: row.ciphertext.clone(),
        nonce: row
            .nonce
            .as_slice()
            .try_into()
            .map_err(|_| CryptoError::Decrypt)?,
    })
}

/// Stores the data key wrapped with the current master key, unless the value was replaced since
/// it was read (its wrapped key is another one then).
async fn store(pool: &PgPool, row: &Row, new: &Sealed) -> Result<(), sqlx::Error> {
    let update = match row.kind.as_str() {
        "address" => {
            "UPDATE providers SET tracking_url_rest_key = $2, tracking_url_rest_key_nonce = $3,
                                  tracking_url_rest_key_version = $4
              WHERE id = $1 AND tracking_url_rest_key = $5"
        }
        "answer" | "build_answer" => {
            "UPDATE human_interventions SET wrapped_key = $2, key_nonce = $3, key_version = $4
              WHERE id = $1 AND wrapped_key = $5"
        }
        "login" => {
            "UPDATE provider_credentials SET wrapped_key = $2, key_nonce = $3, key_version = $4
              -- Held or not (held_at): nothing but the wrapping changes.
              WHERE id = $1 AND wrapped_key = $5"
        }
        _ => {
            "UPDATE organization_webhooks SET wrapped_key = $2, key_nonce = $3, key_version = $4
              WHERE organization_id = $1 AND wrapped_key = $5"
        }
    };
    sqlx::query(update)
        .bind(row.id)
        .bind(&new.wrapped_key)
        .bind(new.key_nonce.as_slice())
        .bind(new.key_version)
        .bind(&row.wrapped_key)
        .execute(pool)
        .await?;
    Ok(())
}

async fn mark(pool: &PgPool, row: &Row, unreadable: bool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE provider_credentials SET unreadable_at = CASE WHEN $2 THEN now() END
          -- Held or not (held_at): one that cannot be read is of no use after its release.
          WHERE id = $1 AND revoked_at IS NULL AND wrapped_key = $3",
    )
    .bind(row.id)
    .bind(unreadable)
    .bind(&row.wrapped_key)
    .execute(pool)
    .await?;
    Ok(())
}

async fn look(
    pool: &PgPool,
    master: Option<&MasterKey>,
    change: bool,
) -> Result<Vec<Tally>, sqlx::Error> {
    let mut tallies: Vec<Tally> = KINDS
        .iter()
        .map(|(_, kind)| Tally {
            kind,
            stored: 0,
            previous_key: 0,
            unreadable: 0,
            unreadable_of: Vec::new(),
        })
        .collect();
    let mut after = (String::new(), Uuid::nil());
    loop {
        let rows = page(pool, &after).await?;
        let Some(last) = rows.last() else { break };
        after = (last.kind.clone(), last.id);
        for row in &rows {
            let Some(at) = KINDS.iter().position(|(kind, _)| *kind == row.kind) else {
                continue;
            };
            let tally = &mut tallies[at];
            tally.stored += 1;
            // Rewrapping opens the value first: one that cannot be opened is never touched.
            let opened = match master {
                Some(master) => sealed(row)
                    .and_then(|s| Ok((master, master.rewrap(&s, &context(row))?)))
                    .ok(),
                None => None,
            };
            // Before the move: the mark is set on the value as it was read.
            if change && row.kind == "login" && row.marked != opened.is_none() {
                mark(pool, row, opened.is_none()).await?;
            }
            if let Some((master, new)) = &opened {
                if row.key_version != master.version {
                    tally.previous_key += 1;
                    if change {
                        store(pool, row, new).await?;
                    }
                }
            } else {
                tally.unreadable += 1;
                tally.unreadable_of.extend(row.about.clone());
            }
        }
    }
    Ok(tallies)
}

/// Counts what is stored, without changing anything.
pub async fn check(pool: &PgPool, master: Option<&MasterKey>) -> Result<Vec<Tally>, sqlx::Error> {
    look(pool, master, false).await
}

/// Moves everything to the current master key and marks the logins that cannot be read. Safe to
/// run beside a working Engine, and twice at once: each value is changed only as it was read.
pub async fn care(pool: &PgPool, master: Option<&MasterKey>) -> Result<Vec<Tally>, sqlx::Error> {
    let tallies = look(pool, master, true).await?;
    for tally in &tallies {
        if tally.previous_key > 0 {
            tracing::info!(
                what = tally.kind,
                moved = tally.previous_key,
                "now encrypted with the current master key"
            );
        }
        if tally.unreadable > 0 {
            tracing::error!(
                what = tally.kind,
                unreadable = tally.unreadable,
                "cannot be decrypted with the master key this Engine has: put the right \
                 CREDENTIAL_MASTER_KEY and CREDENTIAL_KEY_VERSION back, or store them again"
            );
        }
    }
    let unreadable: u64 = tallies.iter().map(|t| t.unreadable).sum();
    if unreadable > 0 {
        sqlx::query(
            "SELECT raise_alert('needs_person', NULL, $1,
                                'secrets_unreadable:' || (now() AT TIME ZONE 'UTC')::date)",
        )
        .bind(json!({ "reason": "secrets_unreadable", "count": unreadable }))
        .execute(pool)
        .await?;
    }
    Ok(tallies)
}

/// `care` every hour: also what an Engine from before a key change still wrote meanwhile.
pub async fn run_loop(pool: PgPool, master: Option<MasterKey>, shutdown: CancellationToken) {
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = tokio::time::sleep(EVERY) => {}
        }
        if let Err(error) = care(&pool, master.as_ref()).await {
            tracing::error!(%error, "the stored secrets could not be checked");
        }
    }
}
