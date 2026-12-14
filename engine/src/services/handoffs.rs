//! DAF Phase 4 (M8, M9): a lookup the program could not finish is handed to the agent, which
//! finishes it from its checkpoint before the fix ships, then fixes the program.
//!
//! The handoff journal (`daf_handoffs`, migration 0077) holds one row per event; a handoff's
//! state is their fold (`daf_handoff_state`). The monitor ([`monitor_once`], every 5 s) is the
//! only writer of system events:
//!
//! 1. `enqueued`: a job ended in `agent_review_required` (its route wakes the agent). The row
//!    holds identifiers only: the code, the wake text's version, the actions allowed.
//! 2. `wake_requested`: a separate event; the agent learns of it through the repair it runs for
//!    the courier, whose trial now includes the stopped lookup's number.
//! 3. `followup`, at most [`MAX_FOLLOWUPS`], each [`FOLLOWUP_AFTER_S`] after the last wake, while
//!    nothing settled it; none while a repair of the courier runs (the recovery is alive) or
//!    the agent said it waits for a person (`waiting_user`).
//! 4. `escalated` to the owner after the last follow-up, or at once on `unresolved`.
//!
//!    A handoff the agent may only inspect is `waiting_user` at once after the wake (DAF Phase
//!    8): it waits for a person to look the shipment up again (no follow-up, no escalation).
//! 5. `superseded`: a later lookup of the shipment finished; nothing is left to do.
//!
//! The agent's channel writes the only other event, `disposition`: `delivered` when the agent
//! finished the lookup ([`finish_lookups`]: the repair's trial read the stopped number), or
//! `unresolved` when the repair failed ([`unresolved_for_adapter`]).

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::credentials::{Audit, audit};
use crate::task::manifest::{Disposition, Wake};
use crate::timestamp::Timestamp;

/// The version of the wake text ([`wake_text`]).
pub const WAKE_VERSION: i32 = 1;
/// How long after a wake (or follow-up) a handoff nothing settled is followed up.
pub const FOLLOWUP_AFTER_S: i64 = 300;
/// Follow-ups before the owner is told.
pub const MAX_FOLLOWUPS: i32 = 2;
/// Only jobs that stopped this recently are handed over (an old one is history, not work).
const ENQUEUE_WITHIN_HOURS: i64 = 24;
const BATCH: i64 = 50;

/// The handoff of a run: `<job>:<attempt>:<stage>`.
pub fn key(job_id: Uuid, attempt: i32) -> String {
    format!("{job_id}:{attempt}:lookup")
}

/// The versioned, numbered instruction the agent works by for a handoff of `code` with the
/// actions `capabilities`. Identifiers only: never a tracking number, a page or an answer.
pub fn wake_text(code: &str, capabilities: &[String]) -> String {
    let may = |action: &str| capabilities.iter().any(|c| c == action);
    let mut steps = vec![format!(
        "1. A lookup stopped with {code}. Read its handoff and the job's evidence (inspect)."
    )];
    if may("finish") {
        steps.push(
            "2. Finish the lookup first: read the stopped number with the candidate fix, by a \
             read-only lookup; never submit an answer again. Report what it read (finish)."
                .into(),
        );
    } else {
        steps.push(
            "2. Do not finish this lookup: its result is unknown or needs a person. Say so \
             (disposition: waiting_user or unresolved)."
                .into(),
        );
    }
    if may("propose_change") {
        steps.push(
            "3. Then find the cause and make the smallest fix, with a test that fails before \
             it and passes after it (propose_change, through a pull request)."
                .into(),
        );
    }
    format!(
        "Wake instruction v{WAKE_VERSION}. Allowed: {}.\n{}",
        capabilities.join(", "),
        steps.join("\n")
    )
}

/// What one monitor pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Pass {
    pub enqueued: usize,
    pub followups: usize,
    pub escalated: usize,
    pub superseded: usize,
    /// Handoffs the agent may only inspect, now waiting for a person (DAF Phase 8).
    pub waiting_user: usize,
}

/// One pass of the monitor. `followup_after_s`: [`FOLLOWUP_AFTER_S`] in production.
pub async fn monitor_once(pool: &PgPool, followup_after_s: i64) -> Result<Pass, sqlx::Error> {
    let mut pass = Pass::default();
    let Ok(manifest) = crate::task::courier::load() else {
        return Ok(pass);
    };
    let mut tx = pool.begin().await?;

    // 1 + 2: enqueue, then wake, the runs that stopped for the agent.
    let stopped: Vec<(Uuid, i32, String)> = sqlx::query_as(
        "SELECT j.id, j.attempt, COALESCE(j.last_error_class::text, 'UNKNOWN') FROM tracking_jobs j
          WHERE j.run_state = 'agent_review_required'
            AND j.completed_at > clock_timestamp() - $1 * interval '1 hour'
            AND NOT EXISTS (SELECT 1 FROM daf_handoffs h
                             WHERE h.job_id = j.id AND h.event = 'enqueued')
          ORDER BY j.completed_at, j.id LIMIT $2
          FOR UPDATE OF j SKIP LOCKED",
    )
    .bind(ENQUEUE_WITHIN_HOURS)
    .bind(BATCH)
    .fetch_all(&mut *tx)
    .await?;
    for (job_id, attempt, code) in stopped {
        let routes = &manifest.exceptions.routes;
        let route = routes.get(&code).or_else(|| {
            code.starts_with("AMBIGUOUS_")
                .then(|| routes.get(crate::task::rules::AMBIGUOUS_ANY))
                .flatten()
        });
        let Some(route) = route else { continue };
        // 09 §8: an `auto_retry` code that may not be retried any more is downgraded to the
        // agent, to inspect only: many of these closures are the Engine's own (a courier
        // switched off, the kill switch, a missing login) and nothing the agent can fix, so it
        // is woken once and the handoff waits for a person (no follow-ups, no escalation).
        let downgraded;
        let route = if route.disposition == Disposition::AutoRetry {
            downgraded = crate::task::manifest::Route {
                disposition: Disposition::Agent,
                wake: Some(Wake::Always),
                allowed_agent_actions: vec!["inspect".to_string()],
                ..route.clone()
            };
            &downgraded
        } else {
            route
        };
        if route.wake != Some(Wake::Always) {
            continue;
        }
        let handoff = key(job_id, attempt);
        let inserted = sqlx::query(
            "INSERT INTO daf_handoffs
                 (id, job_id, handoff_key, event, written_by, code, wake_version, capabilities)
             VALUES ($1, $2, $3, 'enqueued', 'monitor', $4, $5, $6)
             ON CONFLICT DO NOTHING",
        )
        .bind(Uuid::now_v7())
        .bind(job_id)
        .bind(&handoff)
        .bind(&code)
        .bind(WAKE_VERSION)
        .bind(&route.allowed_agent_actions)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        pass.enqueued += inserted as usize;
    }
    // The wake is its own event, also for a handoff whose wake was not written before.
    let woken = sqlx::query(
        "INSERT INTO daf_handoffs (id, job_id, handoff_key, event, written_by)
         SELECT gen_random_uuid(), s.job_id, s.handoff_key, 'wake_requested', 'monitor'
           FROM daf_handoff_state s
          WHERE s.last_wake_at IS NULL AND NOT s.escalated AND NOT s.superseded
         ON CONFLICT DO NOTHING",
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if woken > 0 {
        tracing::info!(woken, "agent handoffs woken");
    }
    // DAF Phase 8 (02 §7): a woken handoff the agent may only inspect (neither finish nor
    // change anything: an answer whose result is unknown, an unconfirmed input) waits for a
    // person to look again. No follow-up wakes the agent for it, and the owner is not told;
    // a later lookup that finishes supersedes it.
    pass.waiting_user = sqlx::query(
        "INSERT INTO daf_handoffs
             (id, job_id, handoff_key, event, written_by, disposition, blocker, required_action)
         SELECT gen_random_uuid(), s.job_id, s.handoff_key, 'disposition', 'monitor', 'waiting_user',
                'the agent may only inspect this lookup',
                'the person looks the shipment up again'
           FROM daf_handoff_state s
          WHERE s.last_wake_at IS NOT NULL AND s.disposition IS NULL
            AND NOT s.escalated AND NOT s.superseded
            -- Only inspect: a route with any other action (finish, a change, a reconcile)
            -- keeps its follow-ups and escalation.
            AND s.capabilities <@ ARRAY['inspect']::text[]
         ON CONFLICT DO NOTHING",
    )
    .execute(&mut *tx)
    .await?
    .rows_affected() as usize;

    // 5: nothing is left to do: a later lookup of the shipment finished, the run is no longer
    // stopped for the agent (cancelled), or the shipment was archived.
    pass.superseded = sqlx::query(
        "INSERT INTO daf_handoffs (id, job_id, handoff_key, event, written_by)
         SELECT gen_random_uuid(), s.job_id, s.handoff_key, 'superseded', 'monitor'
           FROM daf_handoff_state s JOIN tracking_jobs j ON j.id = s.job_id
           JOIN shipments sh ON sh.id = j.shipment_id
          WHERE NOT s.escalated AND NOT s.superseded
            AND s.disposition IS DISTINCT FROM 'delivered'
            AND (j.run_state IS DISTINCT FROM 'agent_review_required'
                 OR sh.archived_at IS NOT NULL
                 OR EXISTS (SELECT 1 FROM tracking_jobs n
                             WHERE n.shipment_id = j.shipment_id AND n.created_at > j.created_at
                               AND n.status = 'COMPLETED'
                               AND n.outcome IN ('SUCCESS', 'NOT_FOUND')))
         ON CONFLICT DO NOTHING",
    )
    .execute(&mut *tx)
    .await?
    .rows_affected() as usize;

    // 3 + 4: follow up what nothing settled, then tell the owner.
    // Only the handoffs to act on now are taken (review of Phase 4: skipped ones taken first
    // filled the batch and stalled every other courier's).
    let open: Vec<(String, Uuid, i32, Option<String>)> = sqlx::query_as(
        "SELECT s.handoff_key, s.job_id, COALESCE(s.followups, 0), s.disposition
           FROM daf_handoff_state s
          WHERE NOT s.escalated AND NOT s.superseded AND s.last_wake_at IS NOT NULL
            AND (s.disposition = 'unresolved'
                 OR (s.disposition IS NULL
                     -- Never in the pass that woke it (`now()`: this pass's start).
                     AND s.last_wake_at < now()
                     AND s.last_wake_at <= clock_timestamp() - $1 * interval '1 second'
                     -- No follow-up while a repair of the courier is alive.
                     AND NOT EXISTS (SELECT 1 FROM tracking_jobs j
                                       JOIN adapters a ON a.id = j.adapter_id
                                       JOIN repair_tasks t ON t.adapter_key = a.key
                                      WHERE j.id = s.job_id
                                        AND t.status IN ('pending', 'running'))))
          ORDER BY s.enqueued_at LIMIT $2",
    )
    .bind(followup_after_s)
    .bind(BATCH)
    .fetch_all(&mut *tx)
    .await?;
    for (handoff, job_id, followups, disposition) in open {
        let escalate = match disposition.as_deref() {
            Some("unresolved") => true,
            Some(_) => continue,
            _ if followups < MAX_FOLLOWUPS => {
                let inserted = sqlx::query(
                    "INSERT INTO daf_handoffs
                         (id, job_id, handoff_key, event, written_by, followup_count)
                     VALUES ($1, $2, $3, 'followup', 'monitor', $4)
                     ON CONFLICT DO NOTHING",
                )
                .bind(Uuid::now_v7())
                .bind(job_id)
                .bind(&handoff)
                .bind(followups + 1)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                pass.followups += inserted as usize;
                false
            }
            _ => true,
        };
        if escalate {
            let inserted = sqlx::query(
                "INSERT INTO daf_handoffs (id, job_id, handoff_key, event, written_by)
                 VALUES ($1, $2, $3, 'escalated', 'monitor') ON CONFLICT DO NOTHING",
            )
            .bind(Uuid::now_v7())
            .bind(job_id)
            .bind(&handoff)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if inserted > 0 {
                pass.escalated += 1;
                tracing::error!(handoff = %handoff, "agent handoff escalated to the owner");
                audit(
                    &mut tx,
                    Audit {
                        action: "handoff.escalated",
                        job_id: Some(job_id),
                        details: Some(json!({ "handoff": handoff, "to": "owner" })),
                        ..Audit::default()
                    },
                )
                .await?;
            }
        }
    }
    tx.commit().await?;
    Ok(pass)
}

/// Runs the monitor every `every` until shutdown.
pub async fn run_monitor(
    pool: PgPool,
    every: std::time::Duration,
    shutdown: tokio_util::sync::CancellationToken,
) {
    loop {
        match monitor_once(&pool, FOLLOWUP_AFTER_S).await {
            Ok(pass) if pass != Pass::default() => tracing::info!(?pass, "handoff monitor pass"),
            Ok(_) => {}
            Err(error) => tracing::error!(%error, "handoff monitor pass failed"),
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(every) => {}
        }
    }
}

/// What the agent's finished lookups did.
#[derive(Debug, PartialEq, Eq)]
pub enum Finished {
    /// How many handoffs were finished.
    Stored(usize),
    /// No running repair for this claim, or no open handoff its results finish.
    Unknown,
    Invalid(String),
}

/// The most lookups one report finishes.
const MAX_RESULTS: usize = 10;

/// M9: the agent finished stopped lookups from their checkpoint. `body`:
/// `{"results": [{"tracking_number", "events", "shipment"?}]}`, what the running repair `task_id`
/// (claimed with `claim_token`) read for the stopped numbers with its candidate fix.
///
/// The checkpoint is checked for each handoff: its job is still `agent_review_required`, it is
/// open (not delivered, escalated or superseded) and its actions include `finish` (never a
/// lookup whose answer's result is unknown). Only a shipment the repair's login may fill
/// (as for a first result). The events are stored as the agent's (`agent_finish`), the shipment
/// status is recomputed, and the handoff is `delivered`.
pub async fn finish_lookups(
    pool: &PgPool,
    task_id: Uuid,
    claim_token: Uuid,
    body: &Value,
) -> Result<Finished, sqlx::Error> {
    use crate::messaging::contracts::{ProviderEvent, has_nul, validate as checks};
    let invalid = |why: &str| Ok(Finished::Invalid(why.to_string()));
    let Some(fields) = body.as_object() else {
        return invalid("the body must be an object");
    };
    if fields.keys().any(|k| k != "results") {
        return invalid("only results");
    }
    let Some(results) = body.get("results").and_then(Value::as_array) else {
        return invalid("results: a list");
    };
    if results.is_empty() || results.len() > MAX_RESULTS {
        return invalid("results: 1 to 10");
    }
    if has_nul(body) || !super::repairs::shows_safely(body) {
        return invalid("a control character or a direction mark in the results");
    }
    let mut parsed = Vec::new();
    for result in results {
        let Some(item) = result.as_object() else {
            return invalid("a result must be an object");
        };
        if item
            .keys()
            .any(|k| !matches!(k.as_str(), "tracking_number" | "events" | "shipment"))
        {
            return invalid("a result has only tracking_number, events and shipment");
        }
        let Some(number) = item
            .get("tracking_number")
            .and_then(Value::as_str)
            .filter(|n| checks::is_tracking_number(n))
        else {
            return invalid("tracking_number: a tracking number");
        };
        let events_value = item.get("events").cloned().unwrap_or(Value::Null);
        if let Err(error) = checks::events(&events_value, "payload") {
            return invalid(&error.to_string());
        }
        let shipment = item.get("shipment").filter(|s| !s.is_null()).cloned();
        if let Some(shipment) = &shipment
            && let Err(error) = checks::shipment(shipment)
        {
            return invalid(&error.to_string());
        }
        let Ok(events) = serde_json::from_value::<Vec<ProviderEvent>>(events_value) else {
            return invalid("events: as a worker's result has them");
        };
        if events.is_empty() {
            return invalid("events: at least one");
        }
        parsed.push((number.to_owned(), events, shipment));
    }

    let mut tx = pool.begin().await?;
    let task: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT adapter_key, login_scope FROM repair_tasks
          WHERE id = $1 AND kind = 'repair' AND status = 'running' AND claim_token = $2
          FOR SHARE",
    )
    .bind(task_id)
    .bind(claim_token)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((adapter_key, scope)) = task else {
        return Ok(Finished::Unknown);
    };
    let mut finished = 0;
    let mut filled = BTreeSet::new();
    for (number, events, shipment) in &parsed {
        let handoffs: Vec<(String, Uuid, Uuid, Uuid)> = sqlx::query_as(
            "SELECT s.handoff_key, s.job_id, sh.id, sh.provider_id
               FROM daf_handoff_state s
               JOIN tracking_jobs j ON j.id = s.job_id
               JOIN adapters a ON a.id = j.adapter_id
               JOIN shipments sh ON sh.id = j.shipment_id
              WHERE a.key = $1 AND sh.tracking_number = $2 AND sh.archived_at IS NULL
                -- Read with an organization's own login: only that organization's shipments.
                AND sh.access_scope = CASE WHEN $3 IN ('public', 'none') THEN 'public' ELSE $3 END
                -- The checkpoint: still stopped for the agent, open, and finishable.
                AND j.run_state = 'agent_review_required'
                AND 'finish' = ANY (s.capabilities)
                AND NOT s.escalated AND NOT s.superseded
                AND s.disposition IS DISTINCT FROM 'delivered'
                -- Someone still waits for it (as for a first result).
                AND EXISTS (SELECT 1 FROM tracking_requests r
                             WHERE r.shipment_id = sh.id AND r.status = 'active')
              ORDER BY s.enqueued_at
              FOR UPDATE OF j, sh",
        )
        .bind(&adapter_key)
        .bind(number)
        .bind(scope.as_deref().unwrap_or("none"))
        .fetch_all(&mut *tx)
        .await?;
        for (handoff, job_id, shipment_id, provider_id) in handoffs {
            // The disposition first: a finish that ran at the same time already delivered it.
            let delivered = sqlx::query(
                "INSERT INTO daf_handoffs (id, job_id, handoff_key, event, written_by, disposition)
                 VALUES ($1, $2, $3, 'disposition', 'agent', 'delivered')
                 ON CONFLICT DO NOTHING",
            )
            .bind(Uuid::now_v7())
            .bind(job_id)
            .bind(&handoff)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if delivered == 0 {
                continue;
            }
            if filled.insert(shipment_id) {
                super::events::store_courier_events(
                    &mut tx,
                    shipment_id,
                    provider_id,
                    None,
                    events,
                    super::events::EventOrigin::AgentFinish,
                )
                .await?;
                if let Some(details) = shipment.as_ref().filter(|d| d.is_object()) {
                    super::events::store_details(&mut tx, shipment_id, details).await?;
                }
                super::events::recompute_shipment_status(&mut tx, shipment_id).await?;
            }
            audit(
                &mut tx,
                Audit {
                    actor_type: "worker",
                    actor_id: Some("ai-repair".into()),
                    action: "handoff.finished",
                    job_id: Some(job_id),
                    details: Some(json!({
                        "handoff": handoff, "task_id": task_id, "events": events.len(),
                    })),
                    ..Audit::default()
                },
            )
            .await?;
            finished += 1;
        }
    }
    if finished == 0 {
        return Ok(Finished::Unknown);
    }
    tx.commit().await?;
    tracing::info!(task_id = %task_id, finished, "the agent finished stopped lookups");
    Ok(Finished::Stored(finished))
}

/// The numbers of the courier `adapter_key`'s stopped lookups the agent may finish, for the
/// trial of its repair (at most `limit`; only shipments of the login's owner `scope`, as the
/// repair's other numbers).
pub(crate) async fn finishable_numbers(
    conn: &mut PgConnection,
    adapter_key: &str,
    scope: &str,
    limit: i64,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT ON (sh.tracking_number) sh.tracking_number
           FROM daf_handoff_state s
           JOIN tracking_jobs j ON j.id = s.job_id
           JOIN adapters a ON a.id = j.adapter_id
           JOIN shipments sh ON sh.id = j.shipment_id
          WHERE a.key = $1 AND sh.archived_at IS NULL
            -- The rule `finish_lookups` applies: only what this login may fill.
            AND sh.access_scope = CASE WHEN $2 IN ('public', 'none') THEN 'public' ELSE $2 END
            AND EXISTS (SELECT 1 FROM tracking_requests r
                         WHERE r.shipment_id = sh.id AND r.status = 'active')
            AND j.run_state = 'agent_review_required' AND 'finish' = ANY (s.capabilities)
            AND NOT s.escalated AND NOT s.superseded
            AND s.disposition IS DISTINCT FROM 'delivered'
          ORDER BY sh.tracking_number
          LIMIT $3",
    )
    .bind(adapter_key)
    .bind(scope)
    .bind(limit)
    .fetch_all(conn)
    .await
}

/// The repair of `adapter_key` failed: the agent could not finish its open handoffs that wait
/// for a fix. They are `unresolved` (the monitor escalates them to the owner).
pub(crate) async fn unresolved_for_adapter(
    conn: &mut PgConnection,
    task_id: Uuid,
    adapter_key: &str,
) -> Result<u64, sqlx::Error> {
    sqlx::query(
        "INSERT INTO daf_handoffs
             (id, job_id, handoff_key, event, written_by, disposition, blocker, required_action)
         SELECT gen_random_uuid(), s.job_id, s.handoff_key, 'disposition', 'agent', 'unresolved',
                'the repair of the courier''s adapter failed',
                'a person looks at the courier and the failed repair'
           FROM daf_handoff_state s
           JOIN tracking_jobs j ON j.id = s.job_id
           JOIN adapters a ON a.id = j.adapter_id
           JOIN shipments sh ON sh.id = j.shipment_id
           JOIN repair_tasks t ON t.id = $2
          WHERE a.key = $1 AND 'propose_change' = ANY (s.capabilities)
            AND NOT s.escalated AND NOT s.superseded
            AND s.disposition IS NULL
            -- Only those this repair could have tried: handed over before it was claimed, of
            -- a shipment its login may fill.
            AND s.enqueued_at < t.claimed_at
            AND sh.access_scope = CASE WHEN COALESCE(t.login_scope, 'none') IN ('public', 'none')
                                       THEN 'public' ELSE t.login_scope END
         ON CONFLICT DO NOTHING",
    )
    .bind(adapter_key)
    .bind(task_id)
    .execute(conn)
    .await
    .map(|r| r.rows_affected())
}

/// A handoff as a platform admin sees it: identifiers and the fold, never a value.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct HandoffView {
    pub key: String,
    pub job_id: Uuid,
    pub code: String,
    pub capabilities: Vec<String>,
    pub wake_version: i32,
    pub enqueued_at: Timestamp,
    pub followups: i32,
    pub disposition: Option<String>,
    pub blocker: Option<String>,
    pub required_action: Option<String>,
    /// `open`, `waiting_user`, `delivered`, `escalated` or `superseded`.
    pub state: String,
}

/// The newest handoffs, open ones first; at most `limit`.
pub async fn list(pool: &PgPool, limit: i64) -> Result<Vec<HandoffView>, sqlx::Error> {
    sqlx::query_as(
        "SELECT handoff_key AS key, job_id, code, capabilities, wake_version, enqueued_at,
                COALESCE(followups, 0) AS followups, disposition, blocker, required_action,
                CASE WHEN superseded THEN 'superseded'
                     WHEN disposition = 'delivered' THEN 'delivered'
                     WHEN escalated THEN 'escalated'
                     WHEN disposition = 'waiting_user' THEN 'waiting_user'
                     ELSE 'open' END AS state
           FROM daf_handoff_state
          ORDER BY (NOT escalated AND NOT superseded
                    AND disposition IS DISTINCT FROM 'delivered') DESC,
                   enqueued_at DESC
          LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await
}
