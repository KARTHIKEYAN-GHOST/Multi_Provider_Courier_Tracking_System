//! DAF Phase 17 (M5; spec 02 §8-§11, 09 §18): what a worker proved before it took work.
//!
//! A worker checks itself when it starts (`courier_adapter_sdk/preflight.py`) and asks here first
//! which checks are needed ([`open`]): all of them after a change of its program, its packages,
//! its Python or browser, or of the stored logins, and when the last full pass is older than
//! [`MAX_AGE_DAYS`]; the quick ones otherwise. [`done`] keeps what ran. The Engine says which
//! checks must be there, so one that is missing counts as failed.
//!
//! A worker that did not pass takes no work. [`failing`] lets a general task's run be refused at
//! once with the reason when the failure lasted [`REFUSES_AFTER_S`] seconds, instead of waiting in a queue nobody reads. A courier's lookup waits as
//! it does while its worker is down. A worker that fails tells so again every few minutes, so
//! one that is gone stops counting after [`FAILING_MINUTES`].
//!
//! [`look`] keeps what the site's public start page said after the change. It stops nothing: a
//! task nobody may run would never fail, and so never be repaired.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::worker_tokens::WorkerIdentity;
use crate::observe::{
    registry::canonical_line,
    writer::{self, Writer},
};

/// After this many days the full checks run again, also without any change.
pub const MAX_AGE_DAYS: i32 = 7;
/// How long a failed check counts after it was last told.
pub const FAILING_MINUTES: i32 = 15;
/// How long a worker counts as working after it last said so (it does every 5 minutes).
pub const WORKING_MINUTES: i32 = 11;
/// A worker that fails this long needs a person.
const ALERT_AFTER_MINUTES: i32 = 5;
/// A worker that fails is tried again within seconds: only a failure that lasts refuses a run.
const REFUSES_AFTER_S: f64 = 90.0;
/// The newest environments of an adapter that are kept.
const KEPT: i64 = 20;
/// Telemetry of one adapter's checks in an hour; more is not written.
const EVENTS_AN_HOUR: i64 = 30;

/// What the checks ran on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Environment {
    pub adapter_version: String,
    pub source_digest: String,
    pub packages_digest: String,
    pub runtime_binary: String,
    pub runtime_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_version: Option<String>,
}

impl Environment {
    fn problem(&self) -> Option<&'static str> {
        let word = |w: &str, most: usize| {
            !w.is_empty() && w.len() <= most && w.bytes().all(|b| b.is_ascii_graphic())
        };
        let digest = |d: &str| d.len() == 16 && d.bytes().all(|b| b.is_ascii_hexdigit());
        if !digest(&self.source_digest) || !digest(&self.packages_digest) {
            return Some("source_digest and packages_digest are 16 hexadecimal digits");
        }
        let browser = self.browser_version.as_deref().is_none_or(|b| word(b, 64));
        // A folder's name may hold a space.
        let binary = self.runtime_binary.len() <= 400
            && !self.runtime_binary.is_empty()
            && !self.runtime_binary.chars().any(char::is_control);
        if !word(&self.adapter_version, 64)
            || !word(&self.runtime_version, 64)
            || !browser
            || !binary
        {
            return Some("the versions and the runtime are plain words");
        }
        None
    }

    /// One digest for all of it.
    pub fn identity(&self) -> String {
        let line = canonical_line(&json!(self));
        format!(
            "sha256:{}",
            &hex::encode(Sha256::digest(line.as_bytes()))[..12]
        )
    }

    /// The checks that must have run.
    fn needed(&self, mode: Mode) -> Vec<&'static str> {
        let mut names = vec!["program", "messages", "fence"];
        if mode == Mode::Full && self.browser_version.is_some() {
            names.push("browser");
        }
        names
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Fast,
    Full,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Mode::Fast => "fast",
            Mode::Full => "full",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Suite {
    pub name: String,
    pub result: SuiteResult,
    pub dur_ms: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SuiteResult {
    Passed,
    Failed,
    Timeout,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Opening {
    pub environment: Environment,
    pub worker_id: String,
    /// It passed before and takes work now.
    #[serde(default)]
    pub working: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub environment: Environment,
    pub worker_id: String,
    pub mode: Mode,
    pub suites: Vec<Suite>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Seen {
    AsExpected,
    Changed,
    Unreachable,
    Blocked,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Look {
    pub result: Seen,
    pub dur_ms: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structure_digest: Option<String>,
    #[serde(default)]
    pub missing: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LookReport {
    pub environment: Environment,
    pub worker_id: String,
    pub look: Look,
}

#[derive(Debug, thiserror::Error)]
pub enum PreflightError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

fn valid(environment: &Environment, worker_id: &str) -> Result<(), PreflightError> {
    if worker_id.is_empty()
        || worker_id.chars().count() > 100
        || worker_id.chars().any(char::is_control)
    {
        return Err(PreflightError::Invalid("worker_id has 1 to 100 characters"));
    }
    match environment.problem() {
        Some(problem) => Err(PreflightError::Invalid(problem)),
        None => Ok(()),
    }
}

/// What the worker is to do.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Opened {
    pub mode: Mode,
    /// Why these checks: `unchanged`, `changed`, `logins_changed`, `old`, `failed`.
    pub trigger: &'static str,
    /// Whether the site's start page was not looked at since the change.
    pub look: bool,
}

/// The stored logins an adapter's work may use: another set is a change, and no value of one is
/// in it.
async fn credential_digest(
    conn: &mut PgConnection,
    adapter_id: Uuid,
) -> Result<String, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT left(encode(sha256(convert_to(coalesce(string_agg(c.id::text, ',' ORDER BY c.id), ''),
                                              'UTF8')), 'hex'), 16)
           FROM provider_credentials c JOIN adapters a ON a.provider_id = c.provider_id
          WHERE a.id = $1 AND c.revoked_at IS NULL AND c.held_at IS NULL
                AND c.unreadable_at IS NULL",
    )
    .bind(adapter_id)
    .fetch_one(conn)
    .await
}

pub async fn open(
    pool: &PgPool,
    worker: &WorkerIdentity,
    opening: &Opening,
) -> Result<Opened, PreflightError> {
    valid(&opening.environment, &opening.worker_id)?;
    let mut conn = pool.acquire().await?;
    let identity = opening.environment.identity();
    if opening.working {
        sqlx::query(
            "UPDATE daf_attestations SET working_at = now() WHERE adapter_id = $1 AND identity = $2",
        )
        .bind(worker.adapter_id)
        .bind(&identity)
        .execute(&mut *conn)
        .await?;
    }
    Ok(needed(&mut conn, worker.adapter_id, &identity)
        .await?
        .opened)
}

struct Needed {
    opened: Opened,
    /// How old the last full pass is, in milliseconds.
    age: Option<i64>,
    /// What the checks before this one said.
    passed: Option<bool>,
}

/// What is needed now.
async fn needed(
    conn: &mut PgConnection,
    adapter_id: Uuid,
    identity: &str,
) -> Result<Needed, sqlx::Error> {
    let logins = credential_digest(conn, adapter_id).await?;
    // Nobody opens a site that is paused or does not want to be asked now.
    let quiet: bool = sqlx::query_scalar(
        "SELECT daf_paused(p.code) IS NOT NULL OR coalesce(p.breaker_until > now(), false)
           FROM adapters a JOIN providers p ON p.id = a.provider_id WHERE a.id = $1",
    )
    .bind(adapter_id)
    .fetch_one(&mut *conn)
    .await?;
    type Known = (bool, String, bool, bool, Option<i64>);
    let known: Option<Known> = sqlx::query_as(
        "SELECT passed, credential_digest,
                coalesce(full_passed_at > now() - make_interval(days => $3), false),
                EXISTS (SELECT 1 FROM daf_site_looks l
                         WHERE l.adapter_id = a.adapter_id AND l.identity = a.identity
                           AND l.at > now() - make_interval(days => $3)),
                (extract(epoch FROM now() - full_passed_at) * 1000)::bigint
           FROM daf_attestations a WHERE adapter_id = $1 AND identity = $2",
    )
    .bind(adapter_id)
    .bind(identity)
    .bind(MAX_AGE_DAYS)
    .fetch_optional(conn)
    .await?;
    Ok(match known {
        None => Needed {
            opened: Opened {
                mode: Mode::Full,
                trigger: "changed",
                look: !quiet,
            },
            age: None,
            passed: None,
        },
        Some((passed, before, young, looked, age)) => {
            let (trigger, mode) = match () {
                // Before "failed": a copy that works must hear of its own old checks, also while
                // another one of the same environment fails.
                () if age.is_some() && !young => ("old", Mode::Full),
                () if !passed => ("failed", Mode::Full),
                // No check uses a login, so the quick ones are enough.
                () if before != logins => ("logins_changed", Mode::Fast),
                () => ("unchanged", Mode::Fast),
            };
            Needed {
                opened: Opened {
                    mode,
                    trigger,
                    look: !looked && !quiet,
                },
                age,
                passed: Some(passed),
            }
        }
    })
}

/// Keeps what ran, and says whether the worker passed.
pub async fn done(
    pool: &PgPool,
    worker: &WorkerIdentity,
    report: &Report,
) -> Result<bool, PreflightError> {
    valid(&report.environment, &report.worker_id)?;
    let name_ok = |n: &str| {
        (1..=40).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
    };
    if report.suites.len() > 20
        || report.suites.iter().any(|s| {
            !name_ok(&s.name)
                || s.detail
                    .as_ref()
                    .is_some_and(|d| d.chars().count() > 200 || d.chars().any(char::is_control))
        })
    {
        return Err(PreflightError::Invalid(
            "at most 20 suites, each with a plain name and a detail of at most 200 characters",
        ));
    }
    let identity = report.environment.identity();
    let mut tx = pool.begin().await?;
    // Two processes of one adapter report one after the other.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('preflight:' || $1::text, 0))")
        .bind(worker.adapter_id)
        .execute(&mut *tx)
        .await?;
    let Needed {
        opened,
        age,
        passed: before,
    } = needed(&mut tx, worker.adapter_id, &identity).await?;
    let all = report
        .environment
        .needed(report.mode)
        .iter()
        .all(|name| report.suites.iter().any(|s| s.name == *name));
    let passed = all
        && report
            .suites
            .iter()
            .all(|s| s.result == SuiteResult::Passed)
        // The quick checks are enough only for what passed them all before.
        && (report.mode == Mode::Full || opened.mode == Mode::Fast);
    let logins = credential_digest(&mut tx, worker.adapter_id).await?;
    let failing_long: bool = sqlx::query_scalar(
        "INSERT INTO daf_attestations AS a (adapter_id, identity, environment, credential_digest, passed,
                mode, suites, worker_id, full_passed_at, failing_since, working_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, CASE WHEN $5 AND $6 = 'full' THEN now() END,
                 CASE WHEN NOT $5 THEN now() END, CASE WHEN $5 THEN now() END)
         ON CONFLICT (adapter_id, identity) DO UPDATE SET
             credential_digest = CASE WHEN $5 THEN EXCLUDED.credential_digest
                                      ELSE a.credential_digest END,
             passed = EXCLUDED.passed, mode = EXCLUDED.mode, suites = EXCLUDED.suites,
             worker_id = EXCLUDED.worker_id, checked_at = now(),
             working_at = coalesce(EXCLUDED.working_at, a.working_at),
             full_passed_at = coalesce(EXCLUDED.full_passed_at, a.full_passed_at),
             failing_since = CASE WHEN $5 THEN NULL
                                  -- Told of it again within the time a failure counts: the same one.
                                  WHEN a.checked_at > now() - make_interval(mins => $10)
                                      THEN coalesce(a.failing_since, now())
                                  ELSE now() END
         RETURNING coalesce(failing_since < now() - make_interval(mins => $9), false)",
    )
    .bind(worker.adapter_id)
    .bind(&identity)
    .bind(json!(report.environment))
    .bind(&logins)
    .bind(passed)
    .bind(report.mode.as_str())
    .bind(json!(report.suites))
    .bind(&report.worker_id)
    .bind(ALERT_AFTER_MINUTES)
    .bind(FAILING_MINUTES)
    .fetch_one(&mut *tx)
    .await?;
    // One message a day, however often it tries and whatever changes meanwhile.
    if failing_long {
        let failed: Vec<&str> = report
            .suites
            .iter()
            .filter(|s| s.result != SuiteResult::Passed)
            .map(|s| s.name.as_str())
            .collect();
        sqlx::query("SELECT raise_alert('needs_person', adapter_courier($1), $2,
                                'preflight_failed:' || $1 || ':' || (now() AT TIME ZONE 'UTC')::date)")
            .bind(&worker.adapter_key)
            .bind(
                json!({"reason": "preflight_failed", "adapter_key": worker.adapter_key,
                         "checks": failed}),
            )
            .execute(&mut *tx)
            .await?;
    }
    // An environment is whatever a worker says it is: only the newest few are kept.
    sqlx::query(
        "DELETE FROM daf_attestations WHERE adapter_id = $1 AND identity NOT IN
                (SELECT identity FROM daf_attestations WHERE adapter_id = $1
                  ORDER BY checked_at DESC LIMIT $2)",
    )
    .bind(worker.adapter_id)
    .bind(KEPT)
    .execute(&mut *tx)
    .await?;
    // A worker that keeps failing tries every few minutes: the first time is the news.
    if passed || before != Some(false) {
        note(
            &mut tx,
            "preflight.done",
            json!({
                "task": worker.adapter_key, "environment": identity, "mode": report.mode,
                "durMs": report.suites.iter().map(|s| s.dur_ms).max().unwrap_or(0),
                "suitesRun": report.suites.len(), "passed": passed, "trigger": opened.trigger,
                "attestationAgeMs": age.map(|ms| ms.max(0)),
            }),
        )
        .await?;
    }
    tx.commit().await?;
    if !passed {
        tracing::warn!(adapter = %worker.adapter_key, worker = %report.worker_id,
                       "a worker did not pass its checks and takes no work");
    }
    Ok(passed)
}

/// Keeps what the site's start page said.
pub async fn look(
    pool: &PgPool,
    worker: &WorkerIdentity,
    report: &LookReport,
) -> Result<(), PreflightError> {
    valid(&report.environment, &report.worker_id)?;
    let seen = &report.look;
    let digest_ok = seen
        .structure_digest
        .as_deref()
        .is_none_or(crate::observe::registry::is_digest);
    if !digest_ok
        || seen.missing.len() > 20
        || seen
            .missing
            .iter()
            .any(|m| m.chars().count() > 200 || m.chars().any(char::is_control))
    {
        return Err(PreflightError::Invalid(
            "the look has a digest and at most 20 selectors of at most 200 characters",
        ));
    }
    let identity = report.environment.identity();
    let mut tx = pool.begin().await?;
    let kept = sqlx::query(
        "INSERT INTO daf_site_looks (adapter_id, identity, look)
         SELECT adapter_id, identity, $3 FROM daf_attestations WHERE adapter_id = $1 AND identity = $2
         ON CONFLICT (adapter_id, identity) DO UPDATE SET look = EXCLUDED.look, at = now()",
    )
    .bind(worker.adapter_id)
    .bind(&identity)
    .bind(json!(seen))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if kept == 0 {
        return Err(PreflightError::Invalid("no checks were reported for this"));
    }
    note(
        &mut tx,
        "canary.done",
        json!({"task": worker.adapter_key, "environment": identity, "result": seen.result,
               "durMs": seen.dur_ms, "structureDigest": seen.structure_digest}),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Telemetry never costs the report.
async fn note(conn: &mut PgConnection, event: &str, data: Value) -> Result<(), sqlx::Error> {
    let lately: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM telemetry_events
          WHERE type IN ('preflight.done', 'canary.done') AND at > now() - interval '1 hour'
            AND event->'data'->>'task' = $1",
    )
    .bind(data["task"].as_str())
    .fetch_one(&mut *conn)
    .await?;
    if lately >= EVENTS_AN_HOUR {
        return Ok(());
    }
    let mut savepoint = sqlx::Connection::begin(conn).await?;
    match writer::append(&mut savepoint, Writer::Preflight, event, data).await {
        Ok(_) => savepoint.commit().await,
        Err(error) => {
            savepoint.rollback().await?;
            tracing::warn!(%error, event, "preflight telemetry not written");
            Ok(())
        }
    }
}

/// Whether this provider's workers failed their checks and none is known to be working. After a
/// broken update the old worker counts as working for up to [`WORKING_MINUTES`] more: until then a
/// run waits in the queue, as before.
pub async fn failing(conn: &mut PgConnection, provider_id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT coalesce(bool_or(NOT t.passed AND t.checked_at > now() - make_interval(mins => $2)
                                 AND t.failing_since < now() - make_interval(secs => $4)), false)
                AND NOT coalesce(bool_or(t.working_at > now() - make_interval(mins => $3)), false)
           FROM daf_attestations t JOIN adapters a ON a.id = t.adapter_id
          WHERE a.provider_id = $1 AND a.enabled",
    )
    .bind(provider_id)
    .bind(FAILING_MINUTES)
    .bind(WORKING_MINUTES)
    .bind(REFUSES_AFTER_S)
    .fetch_one(conn)
    .await
}

/// Every adapter in use with the newest word of its workers, for platform admins.
pub async fn view(pool: &PgPool, adapter: Option<&str>) -> Result<Vec<Value>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
                    'task', a.key,
                    'state', CASE WHEN t.adapter_id IS NULL THEN 'not_reported'
                                  WHEN NOT t.passed AND EXISTS (SELECT 1 FROM daf_attestations w
                                       WHERE w.adapter_id = a.id
                                         AND w.working_at > now() - make_interval(mins => $3))
                                      THEN 'partly'
                                  WHEN NOT t.passed THEN 'failed'
                                  WHEN t.full_passed_at < now() - make_interval(days => $2) THEN 'old'
                                  ELSE 'passed' END,
                    'environment', t.environment, 'identity', t.identity, 'mode', t.mode,
                    'suites', t.suites, 'workerId', t.worker_id, 'checkedAt', t.checked_at,
                    'fullPassedAt', t.full_passed_at, 'failingSince', t.failing_since, 'workingAt', t.working_at,
                    'look', l.look, 'lookedAt', l.at,
                    'pageDiffers', l.look->>'structure_digest' <> before.digest)
           FROM adapters a
           LEFT JOIN LATERAL (SELECT * FROM daf_attestations t WHERE t.adapter_id = a.id
                               ORDER BY t.checked_at DESC LIMIT 1) t ON true
           LEFT JOIN daf_site_looks l ON l.adapter_id = t.adapter_id AND l.identity = t.identity
           -- The look before this one, at an earlier environment.
           LEFT JOIN LATERAL (SELECT p.look->>'structure_digest' AS digest FROM daf_site_looks p
                               WHERE p.adapter_id = t.adapter_id AND p.identity <> t.identity
                                 AND p.at < l.at AND p.look ? 'structure_digest'
                               ORDER BY p.at DESC LIMIT 1) before ON true
          WHERE a.enabled AND ($1::text IS NULL OR a.key = $1)
          ORDER BY a.key",
    )
    .bind(adapter)
    .bind(MAX_AGE_DAYS)
    .bind(WORKING_MINUTES)
    .fetch_all(pool)
    .await
}
