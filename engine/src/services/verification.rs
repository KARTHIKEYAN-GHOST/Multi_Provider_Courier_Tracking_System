//! Review_1 part 3a: a repair is done when its fix is seen working, not when it is merged.
//!
//! Before, a courier's lookups started again 15 minutes after the fix's pull request was
//! merged, whether the new adapter was running or not (the automatic update stopped, its
//! checks failed): requests in that gap hit the old adapter, and the lookups that had failed
//! were looked up again on a timer. Now:
//!
//! 1. After the merge the courier's lookups stay held ([`crate::db::providers`]'s
//!    `under_repair`), except one *canary* lookup at a time ([`send_canaries`]): a shipment
//!    whose failure went into the repair, looked up again every `CANARY_EVERY_MINUTES`.
//! 2. The first lookup made with a version first seen after the merge decides ([`verify`]): it
//!    succeeds, and the fix passes; the new version cannot read the page either, and it fails
//!    (a person is told). Either way the held lookups start again and the shipments whose
//!    lookups failed are looked up again at once.
//! 3. A lookup with the old version decides nothing: the fix is not running yet.
//! 4. Nothing decided `VERIFY_WAIT_HOURS` after the merge ([`expire_verifications`]): the fix
//!    most likely never arrived. The lookups start again and a person is told.

use serde_json::json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::credentials::{Audit, audit};
use super::repairs::{alert_needs_person, look_up_again};
use crate::db::providers::{self, VERIFY_WAIT_HOURS};
use crate::domain::{ErrorClass, JobOutcome, JobTrigger};

/// The first canary waits this long after the merge (the automatic update looks every 2
/// minutes, then rebuilds).
pub const CANARY_FIRST_MINUTES: i32 = 3;
/// A canary is sent again this long after the previous one, while the fix is unverified.
pub const CANARY_EVERY_MINUTES: i32 = 10;

/// What a lookup with a new version says about a fix.
fn verdict(outcome: JobOutcome, class: Option<ErrorClass>) -> Option<&'static str> {
    match (outcome, class) {
        (JobOutcome::Success, _) => Some("passed"),
        // The new version cannot read the courier's answer either.
        (
            JobOutcome::Failure,
            Some(
                ErrorClass::ParseError
                | ErrorClass::SchemaDrift
                | ErrorClass::Internal
                | ErrorClass::AdapterTimeout,
            ),
        ) => Some("failed"),
        // "Not found", the network, a block, a login: nothing about the fix.
        _ => None,
    }
}

/// Records the version a worker ran (`adapter_versions`, Review_1 part 3a: it was never
/// filled) and, when it reports an accepted success, when it last succeeded.
///
/// Every result of an adapter would otherwise update the same row and wait for each other:
/// a new version is inserted without a lock (`DO NOTHING`), and a known one is updated only
/// when its times are over a minute old (read first without a lock; two results doing it at
/// once both write about the same time).
pub async fn seen(
    conn: &mut PgConnection,
    job_id: Uuid,
    version: &str,
    succeeded: bool,
) -> Result<(), sqlx::Error> {
    let inserted = sqlx::query(
        "INSERT INTO adapter_versions (id, adapter_id, version, last_success_at)
         SELECT $1, j.adapter_id, $3, CASE WHEN $4 THEN now() END
           FROM tracking_jobs j WHERE j.id = $2
         ON CONFLICT (adapter_id, version) DO NOTHING",
    )
    .bind(Uuid::now_v7())
    .bind(job_id)
    .bind(version)
    .bind(succeeded)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted > 0 {
        return Ok(());
    }
    let stale: Option<Uuid> = sqlx::query_scalar(
        "SELECT v.id FROM adapter_versions v JOIN tracking_jobs j ON j.adapter_id = v.adapter_id
          WHERE j.id = $1 AND v.version = $2
            AND (v.last_seen_at < now() - interval '1 minute'
                 OR ($3 AND (v.last_success_at IS NULL
                             OR v.last_success_at < now() - interval '1 minute')))",
    )
    .bind(job_id)
    .bind(version)
    .bind(succeeded)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(id) = stale {
        sqlx::query(
            "UPDATE adapter_versions SET last_seen_at = now(),
                    last_success_at = CASE WHEN $2 THEN now() ELSE last_success_at END
              WHERE id = $1",
        )
        .bind(id)
        .bind(succeeded)
        .execute(conn)
        .await?;
    }
    Ok(())
}

/// An accepted result of `adapter_key` `version`: decides the merged fixes of the adapter that
/// wait for it, if the version is new since their merge (module docs). Called in the result's
/// transaction, after [`seen`]. The task rows are taken after the shipment and the job, as the
/// result holds them; [`send_canaries`] takes a task first but never waits for a shipment.
pub async fn verify(
    conn: &mut PgConnection,
    adapter_key: &str,
    job_id: Uuid,
    version: &str,
    outcome: JobOutcome,
    class: Option<ErrorClass>,
) -> Result<(), sqlx::Error> {
    let Some(verdict) = verdict(outcome, class) else {
        return Ok(());
    };
    let decided: Vec<(Uuid, Option<String>)> = sqlx::query_as(
        "UPDATE repair_tasks t
            SET verification = $3, verified_at = now(), updated_at = now()
          WHERE t.kind = 'repair' AND t.adapter_key = $1 AND t.status = 'published'
            AND t.merged_at IS NOT NULL AND t.verification IS NULL
            AND t.adapter_version IS DISTINCT FROM $2
            -- A version first seen after the merge: the fix (an older one still running says
            -- nothing about it).
            AND (SELECT v.first_seen_at FROM adapter_versions v
                   JOIN tracking_jobs j ON j.adapter_id = v.adapter_id
                  WHERE j.id = $4 AND v.version = $2) > t.merged_at
         RETURNING t.id, t.adapter_version",
    )
    .bind(adapter_key)
    .bind(version)
    .bind(verdict)
    .bind(job_id)
    .fetch_all(&mut *conn)
    .await?;
    for (task_id, failing_version) in decided {
        let looked_up_again = match &failing_version {
            Some(failing) => look_up_again(conn, adapter_key, failing).await?,
            None => 0,
        };
        if verdict == "failed" {
            tracing::warn!(adapter = %adapter_key, %version, %task_id,
                "the repaired adapter cannot read the courier's answer either; a person is needed");
            alert_needs_person(
                conn,
                adapter_key,
                "repair_did_not_help",
                &task_id.to_string(),
            )
            .await?;
        } else {
            tracing::info!(adapter = %adapter_key, %version, %task_id, looked_up_again,
                "the repaired adapter works");
        }
        audit(
            conn,
            Audit {
                actor_type: "engine",
                action: "repair.verified",
                allowed: verdict == "passed",
                details: Some(json!({ "task_id": task_id, "adapter_key": adapter_key,
                                      "adapter_version": version, "verification": verdict,
                                      "looked_up_again": looked_up_again })),
                ..Audit::default()
            },
        )
        .await?;
    }
    Ok(())
}

/// Merged fixes not decided `VERIFY_WAIT_HOURS` after their merge: given up on. Their
/// courier's lookups start again (with whatever adapter runs), the failed ones at once, and a
/// person is told: most likely the automatic update is not running or its checks failed.
pub async fn expire_verifications(pool: &PgPool) -> Result<usize, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let expired: Vec<(Uuid, String, Option<String>)> = sqlx::query_as(
        "UPDATE repair_tasks SET verification = 'timed_out', verified_at = now(), updated_at = now()
          WHERE kind = 'repair' AND status = 'published' AND merged_at IS NOT NULL
            AND verification IS NULL AND merged_at < now() - make_interval(hours => $1)
         RETURNING id, adapter_key, adapter_version",
    )
    .bind(VERIFY_WAIT_HOURS as i32)
    .fetch_all(&mut *tx)
    .await?;
    for (task_id, adapter_key, failing_version) in &expired {
        let looked_up_again = match failing_version {
            Some(failing) => look_up_again(&mut tx, adapter_key, failing).await?,
            None => 0,
        };
        tracing::warn!(adapter = %adapter_key, %task_id,
            "the merged fix was never seen working; lookups start again and a person is needed");
        // A general task has no canary: a fix nobody has run yet is no reason to call a person
        // (DAF Phase 14).
        let nobody_ran_it: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM adapters a JOIN providers p ON p.id = a.provider_id
                             WHERE a.key = $1 AND p.kind = 'task')
                AND NOT EXISTS (SELECT 1 FROM tracking_jobs j
                                  JOIN adapters a ON a.id = j.adapter_id
                                  JOIN repair_tasks t ON t.id = $2
                                 WHERE a.key = $1 AND j.created_at > t.merged_at)",
        )
        .bind(adapter_key)
        .bind(task_id)
        .fetch_one(&mut *tx)
        .await?;
        if !nobody_ran_it {
            alert_needs_person(
                &mut tx,
                adapter_key,
                "repair_not_verified",
                &task_id.to_string(),
            )
            .await?;
        }
        audit(
            &mut tx,
            Audit {
                actor_type: "engine",
                action: "repair.verified",
                allowed: false,
                reason: Some("timed_out"),
                details: Some(json!({ "task_id": task_id, "adapter_key": adapter_key,
                                      "verification": "timed_out",
                                      "looked_up_again": looked_up_again })),
                ..Audit::default()
            },
        )
        .await?;
    }
    tx.commit().await?;
    Ok(expired.len())
}

#[derive(sqlx::FromRow)]
struct Waiting {
    id: Uuid,
    adapter_key: String,
    adapter_version: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Canary {
    shipment_id: Uuid,
    provider_id: Uuid,
    tracking_number: String,
}

/// Sends one canary lookup for each merged fix that waits to be seen working and has no canary
/// under way (module docs). Returns how many were sent.
///
/// The due tasks are claimed first in a short transaction of their own (another Engine skips
/// them; the next canary is not before `CANARY_EVERY_MINUTES`). Each canary is then sent in its
/// own transaction, which takes the shipment before the task, as a result does: no task row is
/// held while a lookup is created.
pub async fn send_canaries(pool: &PgPool) -> Result<usize, sqlx::Error> {
    let due: Vec<Waiting> = sqlx::query_as(
        "UPDATE repair_tasks SET canary_at = now()
          WHERE id IN (
                SELECT t.id FROM repair_tasks t
                 WHERE t.kind = 'repair' AND t.status = 'published' AND t.merged_at IS NOT NULL
                   AND t.verification IS NULL
                   AND t.merged_at < now() - make_interval(mins => $1)
                   AND (t.canary_at IS NULL OR t.canary_at < now() - make_interval(mins => $2))
                   AND NOT EXISTS (SELECT 1 FROM tracking_jobs j
                                    WHERE j.id = t.canary_job_id
                                      AND j.status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED',
                                                           'EXPIRED'))
                 FOR UPDATE SKIP LOCKED)
         RETURNING id, adapter_key, adapter_version",
    )
    .bind(CANARY_FIRST_MINUTES)
    .bind(CANARY_EVERY_MINUTES)
    .fetch_all(pool)
    .await?;
    let mut sent = 0;
    for task in due {
        if send_canary(pool, &task).await? {
            sent += 1;
        }
    }
    Ok(sent)
}

async fn send_canary(pool: &PgPool, task: &Waiting) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // A shipment whose failure went into the repair, else any current one of the courier; one
    // with no lookup under way. Skipped, not waited for, if a result holds it. One a canary
    // looked up in the last hour comes last: a canary that said nothing (the parcel is gone,
    // the courier blocked it) is not asked again and again while others could tell.
    let canary: Option<Canary> = sqlx::query_as(
        "SELECT s.id AS shipment_id, s.provider_id, s.tracking_number
           FROM shipments s
           JOIN adapters a ON a.provider_id = s.provider_id AND a.key = $1
          WHERE s.archived_at IS NULL AND s.terminal_at IS NULL
            -- Never a run of a task: it would be done a second time (DAF Phase 13).
            AND s.inputs IS NULL
            AND NOT EXISTS (SELECT 1 FROM tracking_jobs j
                             WHERE j.shipment_id = s.id
                               AND j.status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED', 'EXPIRED'))
          ORDER BY EXISTS (SELECT 1 FROM tracking_jobs j, repair_tasks t
                            WHERE t.id = $3 AND j.shipment_id = s.id
                              AND j.created_at > greatest(t.merged_at, now() - interval '1 hour')),
                   EXISTS (SELECT 1 FROM adapter_failure_samples f
                             JOIN tracking_jobs j ON j.id = f.job_id
                            WHERE f.adapter_key = $1 AND f.adapter_version = $2
                              AND j.shipment_id = s.id) DESC,
                   s.id
          LIMIT 1
          FOR UPDATE OF s SKIP LOCKED",
    )
    .bind(&task.adapter_key)
    .bind(&task.adapter_version)
    .bind(task.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(canary) = canary else {
        return Ok(false);
    };
    let Some(target) = providers::dispatch_target_by_id(&mut tx, canary.provider_id).await? else {
        return Ok(false);
    };
    let target = providers::scoped(&mut tx, target, canary.shipment_id).await?;
    // Switched off, or without a usable login: no lookup can tell.
    if target.blocked_reason().is_some() {
        return Ok(false);
    }
    let Some(job_id) = super::dispatch::ensure_job(
        &mut tx,
        &target,
        canary.shipment_id,
        &canary.tracking_number,
        JobTrigger::Poll,
        Uuid::now_v7(),
        None,
    )
    .await?
    else {
        return Ok(false);
    };
    sqlx::query("UPDATE repair_tasks SET canary_job_id = $2 WHERE id = $1")
        .bind(task.id)
        .bind(job_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    tracing::info!(adapter = %task.adapter_key, task_id = %task.id, %job_id,
        "canary lookup sent for a merged fix");
    Ok(true)
}

/// Whether `job_id` is the canary of a fix still waiting to be seen working: its retries go
/// through the courier's pause like the canary itself.
pub async fn is_canary(conn: &mut PgConnection, job_id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM repair_tasks
                         WHERE canary_job_id = $1 AND kind = 'repair' AND status = 'published'
                           AND merged_at IS NOT NULL AND verification IS NULL)",
    )
    .bind(job_id)
    .fetch_one(conn)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_success_or_an_unreadable_answer_decides() {
        assert_eq!(verdict(JobOutcome::Success, None), Some("passed"));
        for class in [
            ErrorClass::ParseError,
            ErrorClass::SchemaDrift,
            ErrorClass::Internal,
            ErrorClass::AdapterTimeout,
        ] {
            assert_eq!(verdict(JobOutcome::Failure, Some(class)), Some("failed"));
        }
        for class in [
            ErrorClass::NetworkTimeout,
            ErrorClass::Blocked,
            ErrorClass::RateLimited,
            ErrorClass::Http5xx,
            ErrorClass::AuthInvalid,
            ErrorClass::AuthExpired,
        ] {
            assert_eq!(verdict(JobOutcome::Failure, Some(class)), None);
        }
        assert_eq!(verdict(JobOutcome::NotFound, None), None);
    }
}
