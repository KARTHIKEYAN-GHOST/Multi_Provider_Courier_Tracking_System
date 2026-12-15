//! Periodic database-only tasks: the retry scheduler, the reaper, the polling scheduler and
//! maintenance (archiving and retention). They need no broker and keep running while
//! RabbitMQ is unreachable.

use std::time::Duration;

use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use super::{
    close_attempt::RetryPolicy,
    polling::poll_due,
    reaper::reap_expired,
    retention::{self, RetentionSettings, run_maintenance},
    retry_scheduler::open_due_attempts,
};

const BATCH: i64 = 100;

pub async fn run_retry_scheduler(pool: PgPool, interval: Duration, shutdown: CancellationToken) {
    loop {
        match open_due_attempts(&pool, BATCH).await {
            // A full batch means more may be waiting: go again immediately.
            Ok(opened) if opened as i64 == BATCH => continue,
            Ok(_) => {}
            Err(error) => tracing::error!(%error, "retry scheduler failed"),
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

pub async fn run_reaper(
    pool: PgPool,
    interval: Duration,
    policy: RetryPolicy,
    shutdown: CancellationToken,
) {
    loop {
        match reap_expired(&pool, BATCH, policy).await {
            Ok(closed) if closed as i64 == BATCH => continue,
            Ok(_) => {}
            Err(error) => tracing::error!(%error, "reaper failed"),
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

/// How often merged fixes are checked for canaries to send and for having waited too long.
const VERIFICATION_EVERY: Duration = Duration::from_secs(60);

pub async fn run_poll_scheduler(pool: PgPool, interval: Duration, shutdown: CancellationToken) {
    let mut verified_at: Option<tokio::time::Instant> = None;
    loop {
        // Merged fixes waiting to be seen working (Review_1 part 3a): a canary lookup each,
        // and those that waited too long are given up on. Before the due lookups, so that a
        // fix given up on releases its held lookups in this pass.
        if verified_at.is_none_or(|at| at.elapsed() >= VERIFICATION_EVERY) {
            verified_at = Some(tokio::time::Instant::now());
            match super::verification::expire_verifications(&pool).await {
                Ok(0) => {}
                Ok(expired) => tracing::warn!(expired, "merged fixes never seen working"),
                Err(error) => tracing::error!(%error, "checking merged fixes failed"),
            }
            match super::verification::send_canaries(&pool).await {
                Ok(0) => {}
                Ok(sent) => tracing::info!(sent, "canary lookups sent for merged fixes"),
                Err(error) => tracing::error!(%error, "sending canary lookups failed"),
            }
        }
        // Couriers without an adapter: ask the AI repair service for one (Phase 12).
        match super::onboarding::open_build_tasks(&pool).await {
            Ok(0) => {}
            Ok(opened) => tracing::info!(opened, "new-adapter tasks opened"),
            Err(error) => tracing::error!(%error, "opening new-adapter tasks failed"),
        }
        // What people asked for that ended without a result: tried again (DAF Phase 14).
        match super::task_requests::sweep(&pool).await {
            Ok(0) => {}
            Ok(opened) => tracing::info!(opened, "tasks people asked for are worked on again"),
            Err(error) => tracing::error!(%error, "looking after task requests failed"),
        }
        match poll_due(&pool, BATCH).await {
            Ok(stats) if stats.total() as i64 == BATCH => continue,
            Ok(stats) if stats.total() > 0 => {
                tracing::info!(
                    started = stats.started,
                    postponed = stats.postponed,
                    stopped = stats.stopped,
                    "polling scheduler pass"
                );
            }
            Ok(_) => {}
            Err(error) => tracing::error!(%error, "polling scheduler failed"),
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

pub async fn run_maintenance_loop(
    pool: PgPool,
    interval: Duration,
    settings: RetentionSettings,
    shutdown: CancellationToken,
) {
    loop {
        match run_maintenance(&pool, &settings).await {
            Ok(report) if !report.is_empty() => {
                tracing::info!(?report, "maintenance pass");
            }
            Ok(_) => {}
            Err(error) => tracing::error!(%error, "maintenance failed"),
        }
        // An adapter whose lookups mostly fail, and AI tasks nobody picks up (Review_1 part 3a).
        if let Err(error) = super::health::check_health(&pool).await {
            tracing::error!(%error, "checking the adapters' success rates failed");
        }
        if let Err(error) = super::health::flag_unclaimed_tasks(&pool).await {
            tracing::error!(%error, "checking for unclaimed AI tasks failed");
        }
        // Phase 9: number keys and personal data of rows stored before rewritten, a batch at a
        // time (A12, A15); unreachable couriers told about (A17); logins about to expire
        // warned of (A22).
        match retention::rekey_shipments(&pool, retention::REWRITE_BATCH).await {
            Ok(0) => {}
            Ok(rekeyed) => tracing::info!(rekeyed, "number keys rewritten"),
            Err(error) => tracing::error!(%error, "rewriting number keys failed"),
        }
        match retention::mask_stored_events(&pool, retention::REWRITE_BATCH).await {
            Ok(0) => {}
            Ok(masked) => tracing::info!(masked, "stored courier events masked"),
            Err(error) => tracing::error!(%error, "masking stored courier events failed"),
        }
        if let Err(error) = super::breaker::check(&pool).await {
            tracing::error!(%error, "checking unreachable couriers failed");
        }
        if let Err(error) = super::credentials::warn_expiring(&pool).await {
            tracing::error!(%error, "warning of expiring logins failed");
        }
        // Old alerts deleted (bug fixes 9b).
        match super::alerts::delete_old(&pool).await {
            Ok(0) => {}
            Ok(deleted) => tracing::info!(deleted, "old alerts deleted"),
            Err(error) => tracing::error!(%error, "deleting old alerts failed"),
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(interval) => {}
        }
    }
}
