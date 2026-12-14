//! The fix brief (DAF v3 03 §9.2, 13 §8): built deterministically by the monitor when it hands
//! a lookup over, at zero tokens, and stored on the handoff's `enqueued` event. The agent reads
//! it before anything else. Identifiers, codes, digests and counts only: no number, no courier
//! wording.

use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

/// How far back earlier occurrences are counted.
pub const SIMILAR_DAYS: i32 = 60;

/// The brief of the stopped run `job_id` (its run id is the job id) that ended with `code`.
pub async fn build(
    conn: &mut PgConnection,
    job_id: Uuid,
    code: &str,
) -> Result<Value, sqlx::Error> {
    // The exception that stopped the run: fingerprint, stage and step.
    let exception: Option<Value> = sqlx::query_scalar(
        "SELECT event FROM telemetry_events
          WHERE run_id = $1 AND type = 'exception.raised'
          ORDER BY at DESC, seq DESC LIMIT 1",
    )
    .bind(job_id)
    .fetch_optional(&mut *conn)
    .await?;
    let data = exception
        .as_ref()
        .map_or(Value::Null, |e| e["data"].clone());
    let fingerprint = data["fingerprint"].as_str().map(str::to_string);
    let stage = data["stage"]
        .as_str()
        .or_else(|| exception.as_ref().and_then(|e| e["stage"].as_str()))
        .unwrap_or("lookup")
        .to_string();

    // How often it was seen before (by fingerprint, else by code), outside this run.
    let seen_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM telemetry_events
          WHERE type = 'exception.raised' AND run_id IS DISTINCT FROM $1
            AND at > now() - make_interval(days => $4)
            AND CASE WHEN $2::text IS NOT NULL THEN event->'data'->>'fingerprint' = $2
                     ELSE event->'data'->>'code' = $3 END",
    )
    .bind(job_id)
    .bind(&fingerprint)
    .bind(code)
    .bind(SIMILAR_DAYS)
    .fetch_one(&mut *conn)
    .await?;

    // The courier's earlier repairs and what they claimed.
    let repairs: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                    'repairId', r.repair_id, 'category', r.root_cause->>'category',
                    'confidence', r.root_cause->>'confidence',
                    'preventionStatus', r.prevention_status,
                    'sameFingerprint', r.fingerprint IS NOT DISTINCT FROM $2,
                    'activatedAt', t.merged_at)
           FROM daf_repair_records r LEFT JOIN repair_tasks t ON t.id = r.repair_id
           JOIN tracking_jobs j ON j.id = $1 JOIN adapters a ON a.id = j.adapter_id
          WHERE r.adapter_key = a.key
          ORDER BY r.created_at DESC LIMIT 5",
    )
    .bind(job_id)
    .bind(&fingerprint)
    .fetch_all(&mut *conn)
    .await?;

    // The courier's last run in which the stage ended well, before this one.
    let last_good: Option<(Uuid, Value)> = sqlx::query_as(
        "SELECT e.run_id, e.event FROM telemetry_events e
           JOIN tracking_jobs g ON g.id = e.run_id
           JOIN tracking_jobs j ON j.id = $1
          WHERE e.type = 'stage.ended' AND e.event->>'stage' = $2
            AND e.event->'data'->>'outcome' = 'ok'
            AND g.adapter_id = j.adapter_id AND e.run_id <> $1
            -- Bounded (the monitor builds briefs inside its pass).
            AND e.at > now() - make_interval(days => $3)
          ORDER BY e.at DESC, e.seq DESC LIMIT 1",
    )
    .bind(job_id)
    .bind(&stage)
    .bind(SIMILAR_DAYS)
    .fetch_optional(&mut *conn)
    .await?;

    // Script, task and environment changes since the last good run.
    let last_of = |run: Uuid| {
        sqlx::query_scalar::<_, Value>(
            "SELECT event FROM telemetry_events WHERE run_id = $1 ORDER BY at DESC, seq DESC LIMIT 1",
        )
        .bind(run)
    };
    let bad = last_of(job_id).fetch_optional(&mut *conn).await?;
    let mut changes = Vec::new();
    let mut endpoints = json!({ "new": [], "missing": [] });
    if let (Some((good_run, _)), Some(bad)) = (&last_good, &bad) {
        if let Some(good) = last_of(*good_run).fetch_optional(&mut *conn).await? {
            for field in ["scriptDigest", "taskVersion", "envDigest"] {
                if good[field] != bad[field] {
                    changes.push(
                        json!({ "field": field, "lastGood": good[field], "now": bad[field] }),
                    );
                }
            }
        }
        // Endpoints the bad run called that the good one did not, and the other way round.
        let ids = |run: Uuid| {
            sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT endpoint_id FROM daf_endpoint_runs WHERE job_id = $1 ORDER BY 1",
            )
            .bind(run)
        };
        let now: Vec<String> = ids(job_id).fetch_all(&mut *conn).await?;
        let then: Vec<String> = ids(*good_run).fetch_all(&mut *conn).await?;
        endpoints = json!({
            "new": now.iter().filter(|e| !then.contains(e)).take(20).collect::<Vec<_>>(),
            "missing": then.iter().filter(|e| !now.contains(e)).take(20).collect::<Vec<_>>(),
        });
    }

    // What evidence exists for this run.
    let evidence: Vec<String> = sqlx::query_scalar(
        "SELECT x FROM (
             SELECT 'telemetry_events' AS x, 1 AS o
              WHERE EXISTS (SELECT 1 FROM telemetry_events WHERE run_id = $1)
             UNION ALL SELECT 'failure_sample', 2
              WHERE EXISTS (SELECT 1 FROM adapter_failure_samples WHERE job_id = $1)
             UNION ALL SELECT 'network_journal', 3
              WHERE EXISTS (SELECT 1 FROM daf_run_journals
                             WHERE job_id = $1 AND jsonb_array_length(lines) > 0)
             UNION ALL SELECT 'endpoint_runs', 4
              WHERE EXISTS (SELECT 1 FROM daf_endpoint_runs WHERE job_id = $1)
             UNION ALL SELECT 'run_summary', 5
              WHERE EXISTS (SELECT 1 FROM run_summaries WHERE run_id = $1)) e
          ORDER BY o",
    )
    .bind(job_id)
    .fetch_all(&mut *conn)
    .await?;

    Ok(json!({
        "version": 1,
        "runId": job_id,
        "code": code,
        "fingerprint": fingerprint,
        "seenBefore": seen_before,
        "seenWithinDays": SIMILAR_DAYS,
        "linkedRepairs": repairs,
        "lastGoodRun": last_good.as_ref().map(|(run, e)| json!({
            "runId": run, "at": e["at"], "scriptDigest": e["scriptDigest"],
        })),
        // The exception records no step yet (Phase 11 adds step records): null until then.
        "divergedAt": { "stage": stage, "step": data.get("step").cloned().unwrap_or(Value::Null) },
        // Structure digests are recorded from Phase 11 on; until then this is unknown.
        "structureDigestChanged": data.get("structureDigestChanged").cloned().unwrap_or(Value::Null),
        "endpoints": endpoints,
        "changesSinceLastGood": changes,
        "evidence": evidence,
    }))
}
