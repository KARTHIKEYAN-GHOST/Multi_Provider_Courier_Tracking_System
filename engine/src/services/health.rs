//! Review_1 part 3a: an adapter's success rate is watched, and a person is told about work
//! nobody does.
//!
//! A repair opens only when the adapter cannot read the courier's answer (`repairs`). Crashes
//! without a page, timeouts, blocks, rate limits, server errors and lost workers were counted
//! nowhere, so a courier could fail most lookups unnoticed. [`check_health`] counts every
//! accepted run of each adapter's newest version over the last day, and (Phase 6) every attempt
//! the reaper closed because its worker was lost or no worker took it in time, which leaves no
//! run behind and is counted against the newest version; when more than half failed
//! (at least `MIN_RUNS` runs), an `adapter_degraded` alert names the failure classes, once a day
//! per version. Failures that are the user's (a refused login, a challenge not answered) are not
//! counted. [`flag_unclaimed_tasks`] tells a person about an AI task nobody picked up while its
//! courier was paused (`UNCLAIMED_HOURS`, 6 hours: the AI repair service is not running).

use sqlx::PgPool;

/// Fewer runs than this in a day say nothing about an adapter.
pub const MIN_RUNS: i64 = 10;
/// Below this share of successful runs (in percent) an adapter is degraded. "Not found" counts
/// as success: the adapter read the courier's answer.
pub const MIN_SUCCESS_PERCENT: i64 = 50;
/// A task waiting this long for the AI repair service is reported: as long as a repair
/// pauses its courier (`REPAIR_PAUSE_HOURS`), so a person is told when the pause lifts, not
/// 18 hours later (Phase 8.6.3).
pub const UNCLAIMED_HOURS: i32 = crate::db::providers::REPAIR_PAUSE_HOURS as i32;

/// Raises `adapter_degraded` for each adapter whose newest version failed too often in the last
/// day (module docs). Returns how many adapters were found degraded (alerted before or not).
pub async fn check_health(pool: &PgPool) -> Result<usize, sqlx::Error> {
    let degraded: Vec<(String,)> = sqlx::query_as(
        "WITH runs AS (
              SELECT j.adapter_id, l.adapter_version, l.outcome, l.error_class
                FROM adapter_execution_logs l JOIN tracking_jobs j ON j.id = l.job_id
               -- The Engine's clock: finished_at is what the worker says.
               WHERE l.created_at > now() - interval '24 hours'
                 AND l.finished_at IS NOT NULL
                 AND l.disposition = 'accepted'
                 -- The user's to fix, not the adapter's.
                 AND l.error_class IS DISTINCT FROM 'AUTH_INVALID'
                 AND l.error_class IS DISTINCT FROM 'NOT_POSSIBLE'
                 AND l.error_class IS DISTINCT FROM 'INTERVENTION_EXPIRED'
                 AND l.error_class IS DISTINCT FROM 'CHALLENGE_LIMIT_EXCEEDED'
              UNION ALL
              -- Phase 6: attempts the reaper closed (the worker was lost, or no worker took the
              -- job in time) have no execution log. No execution says which version would
              -- have run, so they count against the newest one.
              SELECT j.adapter_id, nv.version, 'FAILURE'::job_outcome, a.error_class
                FROM job_attempts a
                JOIN tracking_jobs j ON j.id = a.job_id
                JOIN LATERAL (SELECT v.version FROM adapter_versions v
                               WHERE v.adapter_id = j.adapter_id
                               ORDER BY v.first_seen_at DESC, v.version DESC LIMIT 1) nv ON true
               WHERE a.closed_by = 'reaper'
                 AND a.error_class IN ('WORKER_LOST', 'QUEUE_WAIT_EXCEEDED')
                 AND a.closed_at > now() - interval '24 hours'),
          newest AS (
              SELECT DISTINCT ON (v.adapter_id) v.adapter_id, v.version
                FROM adapter_versions v
               WHERE v.adapter_id IN (SELECT adapter_id FROM runs)
               ORDER BY v.adapter_id, v.first_seen_at DESC, v.version DESC),
          counted AS (
              SELECT r.adapter_id, r.adapter_version,
                     count(*) AS runs,
                     count(*) FILTER (WHERE r.outcome IN ('SUCCESS', 'NOT_FOUND')) AS succeeded
                FROM runs r
                JOIN newest n ON n.adapter_id = r.adapter_id AND n.version = r.adapter_version
               GROUP BY r.adapter_id, r.adapter_version),
          classes AS (
              SELECT r.adapter_id, jsonb_object_agg(r.class, r.n) AS failures
                FROM (SELECT r.adapter_id, coalesce(r.error_class::text, 'UNKNOWN') AS class,
                             count(*) AS n
                        FROM runs r
                        JOIN newest n ON n.adapter_id = r.adapter_id
                                     AND n.version = r.adapter_version
                       WHERE r.outcome = 'FAILURE'
                       GROUP BY 1, 2) r
               GROUP BY r.adapter_id)
         SELECT a.key FROM counted c
           JOIN adapters a ON a.id = c.adapter_id
           LEFT JOIN classes f ON f.adapter_id = c.adapter_id,
           LATERAL (SELECT raise_alert(
                        'adapter_degraded', adapter_courier(a.key),
                        jsonb_build_object('adapter_key', a.key,
                                           'adapter_version', c.adapter_version,
                                           'runs', c.runs, 'succeeded', c.succeeded,
                                           'failures', coalesce(f.failures, '{}'::jsonb)),
                        a.key || ':' || c.adapter_version || ':' || current_date::text)
                    -- Inside, not in an outer WHERE: the alert is raised for these rows only.
                    WHERE c.runs >= $1 AND c.succeeded * 100 < c.runs * $2
                      -- A courier whose site does not answer or shows a bot wall (A17, A19)
                      -- is paused already: its failures are not the adapter's.
                      AND NOT EXISTS (SELECT 1 FROM providers hp
                                       WHERE hp.id = a.provider_id
                                         AND (hp.unreachable_since IS NOT NULL
                                              OR hp.bot_wall_since IS NOT NULL))) x",
    )
    .bind(MIN_RUNS)
    .bind(MIN_SUCCESS_PERCENT)
    .fetch_all(pool)
    .await?;
    for (adapter,) in &degraded {
        tracing::warn!(%adapter, "most of the adapter's lookups failed in the last day");
    }
    Ok(degraded.len())
}

/// Raises `needs_person` (reason `task_not_picked_up`) for each AI task that waited
/// `UNCLAIMED_HOURS` without the AI repair service taking it, once per task.
pub async fn flag_unclaimed_tasks(pool: &PgPool) -> Result<usize, sqlx::Error> {
    let flagged: Vec<(String,)> = sqlx::query_as(
        "SELECT t.adapter_key FROM repair_tasks t,
                LATERAL (SELECT raise_alert(
                             'needs_person', adapter_courier(t.adapter_key),
                             jsonb_build_object('reason', 'task_not_picked_up',
                                                'adapter_key', t.adapter_key,
                                                'task_id', t.id, 'task_kind', t.kind),
                             'task_not_picked_up:' || t.id::text)
                         -- Inside, not in an outer WHERE: raised for these tasks only.
                         WHERE t.status = 'pending'
                           AND t.created_at < now() - make_interval(hours => $1)
                           AND NOT EXISTS (
                               SELECT 1 FROM alerts a
                                WHERE a.dedupe_key = 'needs_person:task_not_picked_up:' || t.id::text)) x
          WHERE t.status = 'pending'",
    )
    .bind(UNCLAIMED_HOURS)
    .fetch_all(pool)
    .await?;
    for (adapter,) in &flagged {
        tracing::warn!(%adapter, hours = UNCLAIMED_HOURS,
                       "an AI task waited without the AI repair service taking it");
    }
    Ok(flagged.len())
}
