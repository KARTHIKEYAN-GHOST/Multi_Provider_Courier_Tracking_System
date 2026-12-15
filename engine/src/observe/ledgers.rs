//! The cross-run index ledgers beyond runs, environments, privacy notices and agent sessions
//! (DAF Phase 11; 13 §2 and §4): `index/<kind>.jsonl` for closed handoffs, repair records,
//! transport attempts, lifecycle changes, operator actions, deliveries and acceptances.
//!
//! The monitor writes them. Each line is keyed by its record and inserted once (`ON CONFLICT
//! DO NOTHING`), so a pass that fails half way or runs twice repeats nothing. Lines hold ids,
//! codes, labels, counts and times: never a value, a name or free text. Each source is read
//! over a bounded recent window, so a pass stays cheap however long the system has run; a
//! record older than the window when the monitor first sees it is not indexed (the monitor
//! runs every few seconds, so only a long outage loses lines, and `telemetry verify` reports
//! nothing for it: the source rows stay).

use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::registry::canonical_line;
use super::writer::{Writer, append};

/// Every kind of index line, in the order `telemetry export` writes them.
pub const KINDS: &[&str] = &[
    "runs",
    "env",
    "privacy",
    "agent-sessions",
    "handoffs",
    "repairs",
    "transport",
    "lifecycle",
    "operator",
    "deliveries",
    "acceptance",
];

/// How far back each source is read (days). The monitor runs every few seconds, so a short
/// window loses lines only when no Engine ran for that long; every source is read through an
/// index on its time (migration 0088), so a pass stays cheap.
const WINDOW_DAYS: i32 = 2;
/// Records indexed per source and pass.
const BATCH: i64 = 500;
/// A completed run nobody complained about within this many days is accepted (13 record 19).
pub const ACCEPT_AFTER_DAYS: i32 = 7;

/// Inserts one line, once. A line the deny-list refuses, or one too long to store, is replaced
/// by a marker under the same key (logged), so it is never tried again and never holds up the
/// lines after it.
async fn insert_line(
    conn: &mut PgConnection,
    kind: &str,
    key: &str,
    line: &Value,
) -> Result<bool, sqlx::Error> {
    let too_long = canonical_line(line).len() > MAX_LINE_BYTES;
    let refused = super::privacy::scan_value(line, "index").map(|(rule, _)| rule.id());
    if too_long || refused.is_some() {
        tracing::error!(
            kind,
            key,
            ?refused,
            too_long,
            "an index line was not written"
        );
        let marker =
            json!({"key": key, "dropped": if too_long { "line_too_long" } else { "deny_list" }});
        return raw_insert(conn, kind, key, &marker).await;
    }
    raw_insert(conn, kind, key, line).await
}

/// `telemetry_index.line` holds at most this many bytes.
const MAX_LINE_BYTES: usize = 4095;

async fn raw_insert(
    conn: &mut PgConnection,
    kind: &str,
    key: &str,
    line: &Value,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "INSERT INTO telemetry_index (kind, record_key, line) VALUES ($1, $2, $3)
         ON CONFLICT DO NOTHING",
    )
    .bind(kind)
    .bind(key)
    .bind(canonical_line(line))
    .execute(&mut *conn)
    .await?
    .rows_affected()
        == 1)
}

/// Indexes every ledger once. A ledger that fails is logged and counted; the others go on.
pub async fn index_all(pool: &PgPool) -> (usize, usize) {
    let mut indexed = 0;
    let mut failed = 0;
    macro_rules! step {
        ($name:literal, $call:expr) => {
            match $call.await {
                Ok(n) => indexed += n,
                Err(error) => {
                    tracing::error!(ledger = $name, %error, "an index ledger could not be written");
                    failed += 1;
                }
            }
        };
    }
    step!(
        "transport",
        events_ledger(pool, "transport.attempt", "transport")
    );
    step!(
        "lifecycle",
        events_ledger(pool, "lifecycle.changed", "lifecycle")
    );
    step!("handoffs", handoffs(pool));
    step!("repairs", repairs(pool));
    step!("operator", operator(pool));
    step!("deliveries", deliveries(pool));
    step!("acceptance", acceptance(pool));
    (indexed, failed)
}

/// Transport attempts and lifecycle changes are already values-free events: their line is the
/// event's data with its id and time.
async fn events_ledger(pool: &PgPool, event_type: &str, kind: &str) -> anyhow::Result<usize> {
    let rows: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT e.id, jsonb_build_object('id', e.id, 'at', e.event->'at') || (e.event->'data')
           FROM telemetry_events e
          WHERE e.type = $1 AND e.at > now() - make_interval(days => $2)
            AND NOT EXISTS (SELECT 1 FROM telemetry_index i
                             WHERE i.kind = $3 AND i.record_key = e.id::text)
          ORDER BY e.at, e.id
          LIMIT $4",
    )
    .bind(event_type)
    .bind(WINDOW_DAYS)
    .bind(kind)
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    let mut conn = pool.acquire().await?;
    let mut done = 0;
    for (id, line) in rows {
        done += usize::from(insert_line(&mut conn, kind, &id.to_string(), &line).await?);
    }
    Ok(done)
}

/// A handoff's line when it closes (13 record 6): delivered or left unresolved by the agent, or
/// superseded by a newer run of its shipment. Waiting on the user is not closed.
async fn handoffs(pool: &PgPool) -> anyhow::Result<usize> {
    // One line per way it closed (`<key>:<closedBy>`): a handoff left unresolved and delivered
    // later has both.
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "WITH closed AS (
             SELECT h.handoff_key, h.at AS closed_at,
                    CASE WHEN h.event = 'superseded' THEN 'superseded' ELSE h.disposition END AS how
               FROM daf_handoffs h
              WHERE h.at > now() - make_interval(days => $1)
                AND (h.event = 'superseded'
                     OR (h.event = 'disposition' AND h.disposition IN ('delivered', 'unresolved')))
                AND NOT EXISTS (SELECT 1 FROM telemetry_index i
                                 WHERE i.kind = 'handoffs'
                                   AND i.record_key = h.handoff_key || ':'
                                       || CASE WHEN h.event = 'superseded' THEN 'superseded'
                                               ELSE h.disposition END)
              ORDER BY h.at
              LIMIT $2)
         SELECT c.handoff_key || ':' || c.how, jsonb_build_object(
                    'key', c.handoff_key,
                    'runId', min(h.job_id::text),
                    'code', min(h.code),
                    'enqueuedAt', telemetry_ts(min(h.at) FILTER (WHERE h.event = 'enqueued')),
                    'wakeRequestedAt', telemetry_ts(min(h.at) FILTER (WHERE h.event = 'wake_requested')),
                    'followups', count(*) FILTER (WHERE h.event = 'followup'),
                    'escalatedAt', telemetry_ts(min(h.at) FILTER (WHERE h.event = 'escalated')),
                    'disposition', CASE c.how WHEN 'delivered' THEN 'completed_new_run' ELSE 'abandoned' END,
                    'closedBy', c.how,
                    'taskCompleted', c.how = 'delivered',
                    'resolvedAt', telemetry_ts(c.closed_at),
                    'repairId', (SELECT t.id FROM repair_tasks t
                                  WHERE t.request ? 'handoff_job'
                                    AND t.request->>'handoff_job' = min(h.job_id::text)
                                  ORDER BY t.created_at DESC LIMIT 1))
           FROM closed c JOIN daf_handoffs h ON h.handoff_key = c.handoff_key AND h.at <= c.closed_at
          GROUP BY c.handoff_key, c.how, c.closed_at",
    )
    .bind(WINDOW_DAYS)
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    let mut conn = pool.acquire().await?;
    let mut done = 0;
    for (key, line) in rows {
        done += usize::from(insert_line(&mut conn, "handoffs", &key, &line).await?);
    }
    Ok(done)
}

/// A repair record's line when it is written, and a second line when its first live proof
/// arrives (13 record 9: the record's one later patch). The statement is not copied: the line
/// keeps only labels.
async fn repairs(pool: &PgPool) -> anyhow::Result<usize> {
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT r.id::text, jsonb_build_object(
                    'repairId', r.id, 'repairTask', r.repair_id, 'adapterRef', 'adapter:' || r.adapter_key,
                    'stage', r.stage, 'handoffs', cardinality(r.handoff_keys),
                    'handoffKeys', to_jsonb(r.handoff_keys[1:5]),
                    'fingerprint', r.fingerprint,
                    'rootCause', jsonb_build_object('category', r.root_cause->'category',
                                                    'confidence', r.root_cause->'confidence',
                                                    'unprovenBecause', r.root_cause->'unprovenBecause'),
                    'commit', r.commit_sha,
                    'scriptDigestBefore', r.script_digest_before, 'scriptDigestAfter', r.script_digest_after,
                    'regressionTests', cardinality(r.regression_tests),
                    'failBeforePassAfter', r.fail_before_pass_after,
                    'pathId', r.path_id, 'preventionStatus', r.prevention_status,
                    'activatedAt', telemetry_ts(r.created_at))
           FROM daf_repair_records r
          WHERE r.created_at > now() - make_interval(days => $1)
            AND NOT EXISTS (SELECT 1 FROM telemetry_index i
                             WHERE i.kind = 'repairs' AND i.record_key = r.id::text)
          ORDER BY r.created_at, r.id
          LIMIT $2",
    )
    .bind(WINDOW_DAYS)
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    let proofs: Vec<(String, Value)> = sqlx::query_as(
        "SELECT r.id::text || ':proof', jsonb_build_object(
                    'repairId', r.id, 'firstLiveProofRunId', r.first_live_proof_run_id)
           FROM daf_repair_records r
          WHERE r.first_live_proof_run_id IS NOT NULL
            AND r.created_at > now() - make_interval(days => $1)
            AND NOT EXISTS (SELECT 1 FROM telemetry_index i
                             WHERE i.kind = 'repairs' AND i.record_key = r.id::text || ':proof')
          ORDER BY r.created_at, r.id
          LIMIT $2",
    )
    .bind(WINDOW_DAYS)
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    let mut conn = pool.acquire().await?;
    let mut done = 0;
    for (key, line) in rows.into_iter().chain(proofs) {
        done += usize::from(insert_line(&mut conn, "repairs", &key, &line).await?);
    }
    Ok(done)
}

/// What a person's audited action is, as an operator action (13 record 18): the action, and the
/// reason word. `None`: not an operator action.
fn operator_action(action: &str, details: &Value) -> Option<(&'static str, &'static str)> {
    Some(match action {
        "hold.armed" => ("hold_arm", "hold"),
        "hold.decided" => match details.get("action").and_then(Value::as_str) {
            Some("continue") => ("handback", "hold"),
            Some("abort") => ("cancel", "hold"),
            _ => return None,
        },
        "kill_switch.set" => ("kill_switch", "kill_switch_on"),
        "kill_switch.clear" => ("kill_switch", "kill_switch_off"),
        "status_mapping.set" => ("approve", "status_mapping"),
        "status_mapping.rejected" => ("refuse", "status_mapping"),
        "provider.site_approved" | "provider.host_approved" => ("approve", "courier_site"),
        "provider.site_rejected" | "provider.host_rejected" => ("refuse", "courier_site"),
        "lifecycle.changed" => ("approve", "lifecycle"),
        "repair.failed_by_admin" => ("refuse", "repair"),
        "tracking_request.manual_update" => ("inject", "manual_update"),
        _ => return None,
    })
}

const OPERATOR_ACTIONS: &[&str] = &[
    "hold.armed",
    "hold.decided",
    "kill_switch.set",
    "kill_switch.clear",
    "status_mapping.set",
    "status_mapping.rejected",
    "provider.site_approved",
    "provider.host_approved",
    "provider.site_rejected",
    "provider.host_rejected",
    "lifecycle.changed",
    "repair.failed_by_admin",
    "tracking_request.manual_update",
];

/// An audit row: id, actor type, action, job and details.
type AuditRow = (Uuid, String, String, Option<Uuid>, Option<Value>);

/// A person's action from the audit log (its record, never deleted, is the source): an
/// `operator.action` event and its line, together. Only actions a person took (an admin or a
/// user); the program's own are not operator actions.
async fn operator(pool: &PgPool) -> anyhow::Result<usize> {
    let rows: Vec<AuditRow> = sqlx::query_as(
        "SELECT a.id, a.actor_type, a.action, a.job_id, a.details FROM audit_log a
          WHERE a.occurred_at > now() - make_interval(days => $1)
            AND a.actor_type IN ('admin', 'user') AND a.outcome = 'allowed'
            AND a.action = ANY ($2)
            AND (a.action <> 'hold.decided' OR a.details->>'action' IN ('continue', 'abort'))
            AND NOT EXISTS (SELECT 1 FROM telemetry_index i
                             WHERE i.kind = 'operator' AND i.record_key = a.id::text)
          ORDER BY a.occurred_at, a.id
          LIMIT $3",
    )
    .bind(WINDOW_DAYS)
    .bind(OPERATOR_ACTIONS)
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    let mut done = 0;
    for (id, actor, action, job, details) in rows {
        let Some((what, reason)) =
            operator_action(&action, details.as_ref().unwrap_or(&Value::Null))
        else {
            continue;
        };
        let data = json!({
            "action": what, "principal": format!("principal:{actor}"), "runId": job, "reason": reason,
        });
        let mut tx = pool.begin().await?;
        let mut line = data.clone();
        line["auditRef"] = json!(id);
        if insert_line(&mut tx, "operator", &id.to_string(), &line).await? {
            append(&mut tx, Writer::Monitor, "operator.action", data)
                .await
                .map_err(|e| anyhow::anyhow!("operator.action not written: {e}"))?;
            done += 1;
        }
        tx.commit().await?;
    }
    Ok(done)
}

/// A completed run's result was stored in the transaction that completed it: its receipt (13
/// record 10). Written once its summary is, so the run's own events are settled.
async fn deliveries(pool: &PgPool) -> anyhow::Result<usize> {
    let rows: Vec<(Uuid, i32)> = sqlx::query_as(
        "SELECT j.id, j.attempt FROM run_summaries s JOIN tracking_jobs j ON j.id = s.run_id
          WHERE s.written_at > now() - make_interval(days => $1)
            AND j.status = 'COMPLETED' AND j.outcome IN ('SUCCESS', 'NOT_FOUND')
            AND NOT EXISTS (SELECT 1 FROM telemetry_index i
                             WHERE i.kind = 'deliveries' AND i.record_key = s.run_id::text)
          ORDER BY s.written_at, s.run_id
          LIMIT $2",
    )
    .bind(WINDOW_DAYS)
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    let mut done = 0;
    for (run, attempt) in rows {
        let data = json!({
            "runId": run, "key": "store:result", "channel": "api", "attempt": attempt.max(1),
            "state": "confirmed",
        });
        let mut tx = pool.begin().await?;
        if insert_line(&mut tx, "deliveries", &run.to_string(), &data).await? {
            append(&mut tx, Writer::Monitor, "delivery.receipt", data)
                .await
                .map_err(|e| anyhow::anyhow!("delivery.receipt not written: {e}"))?;
            done += 1;
        }
        tx.commit().await?;
    }
    Ok(done)
}

/// A completed run is accepted when `ACCEPT_AFTER_DAYS` passed with no newer lookup of its
/// shipment asked for by a person (13 record 19, `implicit_7d`); a person who looked again
/// within that time did not accept it (`rejected`).
async fn acceptance(pool: &PgPool) -> anyhow::Result<usize> {
    let rows: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT j.id, EXISTS (SELECT 1 FROM tracking_jobs n
                               WHERE n.shipment_id = j.shipment_id AND n.created_at > j.completed_at
                                 AND n.created_at <= j.completed_at + make_interval(days => $1)
                                 AND n.trigger <> 'poll')
           FROM tracking_jobs j
          WHERE j.status = 'COMPLETED' AND j.outcome = 'SUCCESS'
            AND j.completed_at <= now() - make_interval(days => $1)
            AND j.completed_at > now() - make_interval(days => $1 + $2)
            AND EXISTS (SELECT 1 FROM run_summaries s WHERE s.run_id = j.id)
            AND NOT EXISTS (SELECT 1 FROM telemetry_index i
                             WHERE i.kind = 'acceptance' AND i.record_key = j.id::text)
          ORDER BY j.completed_at, j.id
          LIMIT $3",
    )
    .bind(ACCEPT_AFTER_DAYS)
    .bind(WINDOW_DAYS)
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    let mut done = 0;
    for (run, looked_again) in rows {
        let data = json!({
            "runId": run, "basis": if looked_again { "rejected" } else { "implicit_7d" },
            "by": "principal:system",
        });
        let mut tx = pool.begin().await?;
        if insert_line(&mut tx, "acceptance", &run.to_string(), &data).await? {
            append(&mut tx, Writer::Monitor, "run.accepted", data)
                .await
                .map_err(|e| anyhow::anyhow!("run.accepted not written: {e}"))?;
            done += 1;
        }
        tx.commit().await?;
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_persons_known_actions_are_operator_actions() {
        let none = Value::Null;
        assert_eq!(
            operator_action("kill_switch.set", &none),
            Some(("kill_switch", "kill_switch_on"))
        );
        assert_eq!(
            operator_action("hold.decided", &json!({"action": "abort"})),
            Some(("cancel", "hold"))
        );
        assert_eq!(
            operator_action("hold.decided", &json!({"action": "other"})),
            None
        );
        assert_eq!(operator_action("credential.set", &none), None);
        for action in OPERATOR_ACTIONS {
            if *action != "hold.decided" {
                assert!(operator_action(action, &none).is_some(), "{action}");
            }
        }
    }
}
