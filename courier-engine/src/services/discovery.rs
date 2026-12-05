//! Phase 1 (Review_1 features): a courier added by its name only gets its tracking site found,
//! and a platform admin approves it before anything is built.
//!
//! 1. A courier added without a tracking address is 'building' with `discovery = 'searching'`
//!    ([`super::onboarding::add_courier`]; a row inserted by hand with only a name too).
//! 2. [`super::onboarding::open_build_tasks`] opens a task of kind `discover` for it. The repair
//!    service searches the web (one search API, the only host it may ask), picks the official
//!    site by fixed rules, checks it, and reports it here ([`found`]).
//! 3. The courier waits (`discovery = 'waiting'`, alert `domain_waiting`). A platform admin
//!    looks at the site and the checks ([`view`]) and approves it ([`approve`], perhaps with
//!    another address of their own) or rejects it ([`reject`]: the host is never proposed
//!    again; after [`MAX_REJECTIONS`] the courier fails).
//! 4. Approved, the site becomes the courier's tracking address and its only host, and the
//!    adapter is built as for a courier added with its address.
//!
//! The approved host is the fence of everything that follows (the AI's reach while building,
//! the adapter's in production): a look-alike or phishing domain must never get there by
//! itself, so a person decides, once per courier.

use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::credentials::{Audit, audit};
use super::onboarding::{self, host_of, public_host};
use crate::timestamp::Timestamp;

/// Sites a platform admin may reject for one courier before it is marked failed.
pub const MAX_REJECTIONS: usize = 3;
/// The largest evidence the repair service may send with a site (bytes of JSON).
/// Well below the column's limit (64 KiB as jsonb, which can be larger than the text).
pub const MAX_EVIDENCE_BYTES: usize = 16 * 1024;

/// What a courier marked failed after its found sites were rejected shows.
pub const REJECTED_FAILURE: &str = "every site the search found for this courier was rejected; \
     add the courier with its tracking address, or start the search again (admin retry-provider)";

#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("{0}")]
    Invalid(&'static str),
    /// No courier with this code waits for a site to be approved.
    #[error("no courier with this code is waiting for its site to be approved")]
    NotWaiting,
    /// No running discovery task with this id and claim.
    #[error("no such running discovery task")]
    NoTask,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// What became of a site the repair service found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// The courier now waits for a platform admin.
    Waiting,
    /// The task is done, but the courier no longer searches (an admin gave its address, or it
    /// was switched off or failed meanwhile): nothing else changed.
    NoLongerSearching,
}

/// An http(s) address on a public host, as a courier's tracking address must be. Returns it
/// trimmed, with its host.
fn checked_url(url: &str, https_only: bool) -> Result<(String, String), DiscoveryError> {
    let url = url.trim();
    if url.is_empty() || url.chars().count() > 500 {
        return Err(DiscoveryError::Invalid("url: 1-500 characters"));
    }
    if https_only && !url.starts_with("https://") {
        return Err(DiscoveryError::Invalid("url: an https address"));
    }
    let host = host_of(url)
        .filter(|h| public_host(h))
        .ok_or(DiscoveryError::Invalid(
            "url: the http(s) address of the courier's site, on a public host",
        ))?;
    Ok((url.to_string(), host))
}

/// The repair service found the site of the courier of discovery task `task_id` (held by
/// `claim_token`). Ends the task ('done') and lets the courier wait for a platform admin.
pub async fn found(
    pool: &PgPool,
    task_id: Uuid,
    claim_token: Uuid,
    url: &str,
    evidence: &Value,
) -> Result<Found, DiscoveryError> {
    // What the service found is untrusted (it read search results and a stranger's page):
    // only a public https address, and evidence of a bounded size, are kept.
    let (url, host) = checked_url(url, true)?;
    if !evidence.is_object() {
        return Err(DiscoveryError::Invalid("evidence: a JSON object"));
    }
    if serde_json::to_vec(evidence).map_or(true, |bytes| bytes.len() > MAX_EVIDENCE_BYTES) {
        return Err(DiscoveryError::Invalid("evidence: at most 16 KiB"));
    }
    let mut tx = pool.begin().await?;
    let key: Option<String> = sqlx::query_scalar(
        "SELECT adapter_key FROM repair_tasks
          WHERE id = $1 AND kind = 'discover' AND status = 'running' AND claim_token = $2
          FOR UPDATE",
    )
    .bind(task_id)
    .bind(claim_token)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(code) = key else {
        return Err(DiscoveryError::NoTask);
    };
    let courier: Option<(Uuid, Vec<String>)> = sqlx::query_as(
        "SELECT id, discovery_rejected FROM providers
          WHERE code = $1 AND status = 'building' AND enabled AND discovery = 'searching'
          FOR UPDATE",
    )
    .bind(&code)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((_, rejected)) = &courier
        && rejected.contains(&host)
    {
        // The task stays running: the service reports it failed (one try).
        return Err(DiscoveryError::Invalid(
            "url: a host an admin rejected for this courier",
        ));
    }
    sqlx::query(
        "UPDATE repair_tasks SET status = 'done', summary = $2, finished_at = now(),
                                 updated_at = now(), claim_token = NULL
          WHERE id = $1",
    )
    .bind(task_id)
    .bind(&url)
    .execute(&mut *tx)
    .await?;
    let outcome = if let Some((provider_id, _)) = courier {
        sqlx::query(
            "UPDATE providers SET discovery = 'waiting', discovered_url = $2,
                                  discovery_evidence = $3, updated_at = now()
              WHERE id = $1",
        )
        .bind(provider_id)
        .bind(&url)
        .bind(evidence)
        .execute(&mut *tx)
        .await?;
        audit(
            &mut tx,
            Audit {
                actor_type: "worker",
                actor_id: Some("ai-repair".into()),
                action: "provider.site_found",
                allowed: true,
                provider_id: Some(provider_id),
                details: Some(json!({ "task_id": task_id, "code": code, "host": host })),
                ..Audit::default()
            },
        )
        .await?;
        Found::Waiting
    } else {
        Found::NoLongerSearching
    };
    tx.commit().await?;
    if outcome == Found::Waiting {
        tracing::info!(courier = %code, %host, "a site was found; it waits for a platform admin's approval");
    }
    Ok(outcome)
}

/// Who decides.
#[derive(Debug, Clone, Copy)]
pub struct Decider {
    pub user_id: Option<Uuid>,
}

impl Decider {
    fn audit_id(self) -> Option<String> {
        self.user_id.map(|id| id.to_string())
    }
}

/// Approves the site a courier waits with, or `url` instead (the admin's own). The courier is
/// then built from it. Returns the approved host.
pub async fn approve(
    pool: &PgPool,
    code: &str,
    decider: Decider,
    url: Option<&str>,
) -> Result<String, DiscoveryError> {
    let own = url.map(|u| checked_url(u, false)).transpose()?;
    let mut tx = pool.begin().await?;
    let waiting: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT id, discovered_url FROM providers
          WHERE code = $1 AND status = 'building' AND discovery = 'waiting' FOR UPDATE",
    )
    .bind(code)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((provider_id, found_url)) = waiting else {
        return Err(DiscoveryError::NotWaiting);
    };
    let (url, host) = match own {
        Some(own) => own,
        // Checked again: written before this rule, or by hand.
        None => checked_url(&found_url, true)?,
    };
    sqlx::query(
        "UPDATE providers SET discovery = 'approved', tracking_url = $2, hosts = ARRAY[$3::text],
                              notes = COALESCE(NULLIF(notes, ''), 'Tracked at ' || $2),
                              discovery_decided_by = $4, discovery_decided_at = now(),
                              updated_at = now()
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(&url)
    .bind(&host)
    .bind(decider.user_id)
    .execute(&mut *tx)
    .await?;
    audit(
        &mut tx,
        Audit {
            actor_type: "admin",
            actor_id: decider.audit_id(),
            action: "provider.site_approved",
            allowed: true,
            provider_id: Some(provider_id),
            details: Some(json!({ "code": code, "host": host,
                                  "own_address": url != found_url })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    // Approved: the build is asked for now; the background loop asks again if this fails.
    if let Err(error) = onboarding::open_build_tasks(pool).await {
        tracing::error!(%error, courier = %code, "the build of an approved courier is asked for later");
    }
    Ok(host)
}

/// Whether a rejection sent the courier back to searching or failed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejected {
    SearchingAgain,
    Failed,
}

/// Rejects the site a courier waits with: its host is never proposed again, and the search
/// starts over; after `MAX_REJECTIONS` the courier is marked failed.
pub async fn reject(
    pool: &PgPool,
    code: &str,
    decider: Decider,
    reason: Option<&str>,
) -> Result<Rejected, DiscoveryError> {
    let reason = reason.map(str::trim).filter(|r| !r.is_empty());
    if reason.is_some_and(|r| r.chars().count() > 500) {
        return Err(DiscoveryError::Invalid("reason: at most 500 characters"));
    }
    let mut tx = pool.begin().await?;
    let waiting: Option<(Uuid, String, Vec<String>)> = sqlx::query_as(
        "SELECT id, discovered_url, discovery_rejected FROM providers
          WHERE code = $1 AND status = 'building' AND discovery = 'waiting' FOR UPDATE",
    )
    .bind(code)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((provider_id, found_url, mut rejected)) = waiting else {
        return Err(DiscoveryError::NotWaiting);
    };
    // A found address always has a host (checked when it was found); the whole address is
    // remembered otherwise, so the rejection still counts.
    let host = host_of(&found_url).unwrap_or_else(|| found_url.chars().take(253).collect());
    if !rejected.contains(&host) {
        rejected.push(host.clone());
    }
    // Rejected hosts are kept across `admin retry-provider`; the rejections that fail the
    // courier are those of this round (since its build started), this one included.
    let earlier: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log a, providers p
          WHERE p.id = $1 AND a.provider_id = p.id AND a.action = 'provider.site_rejected'
            AND a.occurred_at >= COALESCE(p.build_started_at, p.created_at)",
    )
    .bind(provider_id)
    .fetch_one(&mut *tx)
    .await?;
    let outcome = if earlier + 1 >= MAX_REJECTIONS as i64 {
        Rejected::Failed
    } else {
        Rejected::SearchingAgain
    };
    sqlx::query(
        "UPDATE providers SET discovery = 'searching', discovered_url = NULL,
                              discovery_evidence = NULL, discovery_rejected = $2,
                              discovery_decided_by = $3, discovery_decided_at = now(),
                              status = CASE WHEN $4 THEN 'failed' ELSE status END,
                              build_failure = CASE WHEN $4 THEN $5 ELSE build_failure END,
                              updated_at = now()
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(&rejected)
    .bind(decider.user_id)
    .bind(outcome == Rejected::Failed)
    .bind(REJECTED_FAILURE)
    .execute(&mut *tx)
    .await?;
    audit(
        &mut tx,
        Audit {
            actor_type: "admin",
            actor_id: decider.audit_id(),
            action: "provider.site_rejected",
            allowed: true,
            provider_id: Some(provider_id),
            details: Some(json!({ "code": code, "host": host, "reason": reason,
                                  "rejected": rejected.len() })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    if outcome == Rejected::SearchingAgain
        && let Err(error) = onboarding::open_build_tasks(pool).await
    {
        tracing::error!(%error, courier = %code, "the new search is asked for later");
    }
    Ok(outcome)
}

/// A courier's discovery, as a platform admin sees it.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct View {
    pub code: String,
    pub name: String,
    pub status: String,
    /// searching, waiting or approved; null when the address was given when it was added.
    pub discovery: Option<String>,
    pub discovered_url: Option<String>,
    /// What the repair service's checks saw. Read from search results and the courier's
    /// page: untrusted text, shown as data.
    pub evidence: Option<Value>,
    pub rejected_hosts: Vec<String>,
    pub tracking_url: Option<String>,
    pub decided_at: Option<Timestamp>,
    pub build_failure: Option<String>,
}

macro_rules! view_sql {
    () => {
        "SELECT code, name, status, discovery, discovered_url,
                discovery_evidence AS evidence, discovery_rejected AS rejected_hosts,
                tracking_url, discovery_decided_at AS decided_at, build_failure
           FROM providers"
    };
}

pub async fn view(pool: &PgPool, code: &str) -> Result<Option<View>, sqlx::Error> {
    sqlx::query_as::<_, View>(concat!(view_sql!(), " WHERE code = $1"))
        .bind(code)
        .fetch_optional(pool)
        .await
}

/// Couriers that search for their site or wait for an admin, oldest first.
pub async fn pending(pool: &PgPool) -> Result<Vec<View>, sqlx::Error> {
    sqlx::query_as::<_, View>(concat!(
        view_sql!(),
        " WHERE status = 'building' AND discovery IN ('searching', 'waiting')
          ORDER BY created_at, code LIMIT 200"
    ))
    .fetch_all(pool)
    .await
}
