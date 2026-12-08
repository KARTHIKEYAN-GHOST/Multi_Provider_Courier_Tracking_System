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
use super::psl;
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
    /// Confirming needs a courier with a site that is not waiting for approval (Phase 3).
    #[error("this courier has no site to confirm (approve a waiting one instead)")]
    NothingToConfirm,
    /// The address's query must be stored encrypted, and there is no credential store.
    #[error("the address's query cannot be stored: no CREDENTIAL_MASTER_KEY")]
    NoCredentialStore,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// What became of a site the repair service found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// The courier now waits for a platform admin.
    Waiting,
    /// The site met the owner's rule for automatic approval (Phase 4): the courier's official
    /// website on Wikidata has the same registrable domain, nobody gave secrets for it, and no
    /// live courier's domain is a near miss of it. It is built now, with a negative control.
    AutoApproved,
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
        let verdict = auto_approval(&mut tx, provider_id, &host, evidence).await?;
        if let Ok(domain) = &verdict {
            sqlx::query(
                "UPDATE providers SET discovery = 'approved', discovered_url = $2,
                                      discovery_evidence = $3, tracking_url = $2,
                                      hosts = ARRAY[$4::text], domain = $5,
                                      site_approved_by = 'auto', discovery_decided_at = now(),
                                      updated_at = now()
                  WHERE id = $1",
            )
            .bind(provider_id)
            .bind(&url)
            .bind(evidence)
            .bind(&host)
            .bind(domain)
            .execute(&mut *tx)
            .await?;
            audit(
                &mut tx,
                Audit {
                    actor_type: "engine",
                    action: "provider.site_auto_approved",
                    allowed: true,
                    provider_id: Some(provider_id),
                    details: Some(json!({
                        "task_id": task_id, "code": code, "host": host, "domain": domain,
                        "url": url,
                        "official_website": evidence.get("official_website"),
                    })),
                    ..Audit::default()
                },
            )
            .await?;
        }
        // Why it was not approved by itself, for the admin; a search result never is, so
        // nothing is added to its evidence.
        let mut evidence = evidence.clone();
        if let Err(failed) = &verdict
            && *failed != NOT_FROM_WIKIDATA
        {
            evidence["auto_approval"] = json!(failed);
        }
        sqlx::query(
            "UPDATE providers SET discovery = 'waiting', discovered_url = $2,
                                  discovery_evidence = $3, updated_at = now()
              WHERE id = $1 AND discovery = 'searching'",
        )
        .bind(provider_id)
        .bind(&url)
        .bind(&evidence)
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
        if verdict.is_ok() {
            Found::AutoApproved
        } else {
            Found::Waiting
        }
    } else {
        Found::NoLongerSearching
    };
    tx.commit().await?;
    match outcome {
        Found::Waiting => {
            tracing::info!(courier = %code, %host, "a site was found; it waits for a platform admin's approval");
        }
        Found::AutoApproved => {
            tracing::info!(courier = %code, %host, "a site was found and approved automatically; it is built now");
            if let Err(error) = onboarding::open_build_tasks(pool).await {
                tracing::error!(%error, courier = %code, "the build of an approved courier is asked for later");
            }
        }
        Found::NoLongerSearching => {}
    }
    Ok(outcome)
}

const NOT_FROM_WIKIDATA: &str = "not from Wikidata";

/// Whether a found site may be approved without a person (the owner's rule, Phase 4): the
/// registrable domain of the site, or why not (the first rule that failed, kept in the
/// evidence for the admin). Every rule must hold:
///
/// 1. The site came from Wikidata, which names the courier's official website (P856).
/// 2. The site's registrable domain and that website's are the same, and acceptable (no
///    public suffix, no shared hosting). Both are computed here from the addresses: domain
///    strings in the evidence are the repair service's words and are not trusted.
/// 3. Nobody gave secrets for this courier, ever (held, used or revoked): their secrets must
///    never reach a site no person approved (critique H4).
/// 4. No live courier's domain is one or two edits from it (`skyklng.co` beside `skyking.co`,
///    critique M9).
///
/// The build then also tries a made-up number (the negative control); a site answering it
/// with data goes back to a person (`repairs::finish`, `site_unverified`).
async fn auto_approval(
    tx: &mut sqlx::PgConnection,
    provider_id: Uuid,
    host: &str,
    evidence: &Value,
) -> Result<Result<String, &'static str>, sqlx::Error> {
    if evidence.get("source").and_then(Value::as_str) != Some("wikidata") {
        return Ok(Err(NOT_FROM_WIKIDATA));
    }
    let Some(official) = evidence.get("official_website").and_then(Value::as_str) else {
        return Ok(Err("no official website on Wikidata"));
    };
    let site_domain = psl::registrable(host);
    let official_domain = host_of(official.trim()).and_then(|h| psl::registrable(&h));
    let domain = match (site_domain, official_domain) {
        (Some(site), Some(official)) if site == official => site,
        _ => {
            return Ok(Err(
                "the site's domain is not the official website's on Wikidata",
            ));
        }
    };
    if !psl::acceptable_domain(&domain) {
        return Ok(Err(
            "shared hosting or a public suffix, not a courier's own domain",
        ));
    }
    let secrets: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM provider_credentials
                         -- Any requester row: held_at set or not, revoked or not.
                         WHERE provider_id = $1 AND origin = 'requester')",
    )
    .bind(provider_id)
    .fetch_one(&mut *tx)
    .await?;
    if secrets {
        return Ok(Err("a requester gave secrets for this courier"));
    }
    let live: Vec<(Option<String>, Vec<String>)> =
        sqlx::query_as("SELECT domain, hosts FROM providers WHERE status = 'live' AND id <> $1")
            .bind(provider_id)
            .fetch_all(&mut *tx)
            .await?;
    let near = live.iter().any(|(their_domain, hosts)| {
        let theirs = their_domain
            .clone()
            .or_else(|| hosts.first().and_then(|h| psl::registrable(h)));
        theirs.is_some_and(|d| (1..=2).contains(&super::intake::damerau(&d, &domain)))
    });
    if near {
        return Ok(Err("its domain is a near miss of a live courier's domain"));
    }
    Ok(Ok(domain))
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

/// What an approval opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approved {
    /// The approved host: logins and answers go only there.
    pub host: String,
    /// Its registrable domain (Phase 4), which the AI may reach for requests without secrets;
    /// None on shared hosting or a public suffix, where only the exact host is reachable.
    pub domain: Option<String>,
}

/// What the answer says when an approved site opens no domain.
pub const EXACT_HOST_ONLY: &str =
    "shared hosting or a public suffix: only the exact host is reachable";

/// Approves the site a courier waits with, or `url` instead (the admin's own). The courier is
/// then built from it.
pub async fn approve(
    pool: &PgPool,
    store: Option<&super::credentials::PgSecretStore>,
    code: &str,
    decider: Decider,
    url: Option<&str>,
) -> Result<Approved, DiscoveryError> {
    let own = url.map(|u| checked_url(u, false)).transpose()?;
    // Phase 6 (the critique's leak): only scheme, host, port and path of the admin's own
    // address are kept readable; its query and fragment are stored encrypted.
    let own = match own {
        Some((url, host)) => {
            let (plain, rest) =
                super::intake::split_url_keep_path(&url).ok_or(DiscoveryError::Invalid(
                    "url: the http(s) address of the courier's site, on a public host",
                ))?;
            if !rest.is_empty() && store.is_none() {
                return Err(DiscoveryError::NoCredentialStore);
            }
            Some((plain, host, rest))
        }
        None => None,
    };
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
    let (url, host, rest) = match own {
        Some(own) => own,
        // Checked again: written before this rule, or by hand. A found address keeps only its
        // readable part too: search results can carry a query.
        None => {
            let (url, host) = checked_url(&found_url, true)?;
            let plain = super::intake::split_url_keep_path(&url)
                .map(|(plain, _)| plain)
                .unwrap_or(url);
            (plain, host, String::new())
        }
    };
    if let Some(store) = store {
        super::credentials::seal_for_provider(&mut tx, store, provider_id, &rest).await?;
    }
    // The whole registrable domain opens only when it is a company's own: on vercel.app or
    // wixsite.com every other tenant would be reachable too (critique M1).
    let domain = psl::domain_for_host(&host);
    sqlx::query(
        "UPDATE providers SET discovery = 'approved', tracking_url = $2, hosts = ARRAY[$3::text],
                              notes = COALESCE(NULLIF(notes, ''), 'Tracked at ' || $2),
                              discovery_decided_by = $4, discovery_decided_at = now(),
                              site_approved_by = 'admin', domain = $5, updated_at = now()
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(&url)
    .bind(&host)
    .bind(decider.user_id)
    .bind(&domain)
    .execute(&mut *tx)
    .await?;
    // A platform admin has looked at the site: what requesters typed may now be used there.
    let released = super::credentials::release_held(&mut tx, provider_id).await?;
    audit(
        &mut tx,
        Audit {
            actor_type: "admin",
            actor_id: decider.audit_id(),
            action: "provider.site_approved",
            allowed: true,
            provider_id: Some(provider_id),
            details: Some(json!({ "code": code, "host": host, "domain": domain,
                                  "own_address": url != found_url,
                                  "held_secrets_released": released })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    // Approved: the build is asked for now; the background loop asks again if this fails.
    if let Err(error) = onboarding::open_build_tasks(pool).await {
        tracing::error!(%error, courier = %code, "the build of an approved courier is asked for later");
    }
    Ok(Approved { host, domain })
}

/// Confirms the site of a courier that is not waiting for approval (its adder's address, or one
/// approved automatically) as a platform admin's own approval, and releases the secrets
/// requesters gave for it (Phase 3). Returns how many were released.
pub async fn confirm(pool: &PgPool, code: &str, decider: Decider) -> Result<u32, DiscoveryError> {
    let mut tx = pool.begin().await?;
    let courier: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM providers
          WHERE code = $1 AND enabled AND discovery IS DISTINCT FROM 'waiting'
            AND discovery IS DISTINCT FROM 'searching'
            AND (tracking_url IS NOT NULL OR cardinality(hosts) > 0)
          FOR UPDATE",
    )
    .bind(code)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(provider_id) = courier else {
        return Err(DiscoveryError::NothingToConfirm);
    };
    sqlx::query(
        "UPDATE providers SET site_approved_by = 'admin', discovery_decided_by = $2,
                              discovery_decided_at = now(), updated_at = now()
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(decider.user_id)
    .execute(&mut *tx)
    .await?;
    let released = super::credentials::release_held(&mut tx, provider_id).await?;
    audit(
        &mut tx,
        Audit {
            actor_type: "admin",
            actor_id: decider.audit_id(),
            action: "provider.site_confirmed",
            allowed: true,
            provider_id: Some(provider_id),
            details: Some(json!({ "code": code, "held_secrets_released": released })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    if let Err(error) = onboarding::open_build_tasks(pool).await {
        tracing::error!(%error, courier = %code, "the build of a confirmed courier is asked for later");
    }
    Ok(released)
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

/// How a platform admin lets a waiting host in (Phase 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostUse {
    /// Read once as plain text by the AI, never sent a secret, never written into an adapter.
    Doc,
    /// One of the courier's hosts: the adapter may send the courier's login there. Only for a
    /// host the AI asked for.
    Api,
}

/// Why a host decision changed nothing.
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("no courier with this code has a host waiting")]
    NotWaiting,
    #[error("{0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// id, pending_host, pending_host_source, hosts, doc_hosts, status, domain.
type WaitingHost = (
    Uuid,
    Option<String>,
    Option<String>,
    Vec<String>,
    Vec<String>,
    String,
    Option<String>,
);

/// Approves the host waiting for a courier, exactly as it waits (Phase 6, M6).
pub async fn approve_host(
    pool: &PgPool,
    code: &str,
    decider: Decider,
    host: &str,
    use_as: HostUse,
) -> Result<(), HostError> {
    let host = host.trim().to_ascii_lowercase();
    let mut tx = pool.begin().await?;
    let waiting: Option<WaitingHost> = sqlx::query_as(
        "SELECT id, pending_host, pending_host_source, hosts, doc_hosts, status, domain
               FROM providers WHERE code = $1 FOR UPDATE",
    )
    .bind(code)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((provider_id, Some(pending), Some(source), hosts, doc_hosts, status, _domain)) =
        waiting
    else {
        return Err(HostError::NotWaiting);
    };
    if pending != host {
        return Err(HostError::Invalid(
            "host: give exactly the host that waits (see list-discoveries)",
        ));
    }
    match use_as {
        HostUse::Doc => {
            if doc_hosts.len() >= 5 {
                return Err(HostError::Invalid("host: at most five read-only hosts"));
            }
            sqlx::query(
                "UPDATE providers SET doc_hosts = array_append(doc_hosts, $2) WHERE id = $1",
            )
            .bind(provider_id)
            .bind(&host)
            .execute(&mut *tx)
            .await?;
        }
        HostUse::Api => {
            if source != "agent" {
                return Err(HostError::Invalid(
                    "as: a user's link is only ever read (doc), never sent a login",
                ));
            }
            if hosts.len() >= 5 {
                return Err(HostError::Invalid("host: at most five hosts"));
            }
            // The domain is kept: the page and its key endpoint on other subdomains (learned
            // at run time, never listed) stay reachable. The approved host is one more exact
            // host; the scaffold then writes no domain line for the deploy gate, and the guard
            // and the fence check hosts OR domain as before.
            sqlx::query("UPDATE providers SET hosts = array_append(hosts, $2) WHERE id = $1")
                .bind(provider_id)
                .bind(&host)
                .execute(&mut *tx)
                .await?;
        }
    }
    sqlx::query(
        "UPDATE providers SET pending_host = NULL, pending_host_source = NULL, updated_at = now(),
                              build_started_at = CASE WHEN status = 'building' THEN now()
                                                      ELSE build_started_at END
          WHERE id = $1",
    )
    .bind(provider_id)
    .execute(&mut *tx)
    .await?;
    audit(
        &mut tx,
        Audit {
            actor_type: "admin",
            actor_id: decider.audit_id(),
            action: "provider.host_approved",
            allowed: true,
            provider_id: Some(provider_id),
            details: Some(json!({ "code": code, "host": host, "source": source,
                                  "as": if use_as == HostUse::Doc { "doc" } else { "api" } })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    if status == "building"
        && let Err(error) = onboarding::open_build_tasks(pool).await
    {
        tracing::error!(%error, courier = %code, "the build is asked for later");
    }
    Ok(())
}

/// Rejects the host waiting for a courier. One the AI asked for fails the build: it said the
/// courier cannot be reached without it.
pub async fn reject_host(pool: &PgPool, code: &str, decider: Decider) -> Result<(), HostError> {
    let mut tx = pool.begin().await?;
    let rejected: Option<(Uuid, String, String)> = sqlx::query_as(
        "UPDATE providers p SET pending_host = NULL, pending_host_source = NULL, updated_at = now(),
                status = CASE WHEN q.pending_host_source = 'agent' AND p.status = 'building'
                              THEN 'failed' ELSE p.status END,
                build_failure = CASE WHEN q.pending_host_source = 'agent' AND p.status = 'building'
                                     THEN $2 ELSE p.build_failure END
           FROM (SELECT id, pending_host, pending_host_source FROM providers
                  WHERE code = $1 AND pending_host IS NOT NULL FOR UPDATE) q
          WHERE p.id = q.id
         RETURNING p.id, q.pending_host, q.pending_host_source",
    )
    .bind(code)
    .bind(super::repairs::HOST_REJECTED)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((provider_id, host, source)) = rejected else {
        return Err(HostError::NotWaiting);
    };
    audit(
        &mut tx,
        Audit {
            actor_type: "admin",
            actor_id: decider.audit_id(),
            action: "provider.host_rejected",
            allowed: true,
            provider_id: Some(provider_id),
            details: Some(json!({ "code": code, "host": host, "source": source })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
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
    /// Secrets requesters gave for this courier wait, held (Phase 3).
    pub held_secrets: bool,
    /// admin, adder or auto: who approved the site the courier is reached at.
    pub site_approved_by: Option<String>,
    /// The registrable domain its approved site opens (Phase 4); null: exact hosts only.
    pub domain: Option<String>,
    /// Held secrets wait while no platform admin approved the site: approve a waiting site,
    /// or confirm the one in use (`POST /v1/providers/{code}/discovery/confirm`).
    pub confirm_needed: bool,
    /// A host outside the courier's domain waiting for a platform admin (Phase 6), where it
    /// came from (`user_link` or `agent`) and what that means in words.
    pub pending_host: Option<String>,
    pub pending_host_source: Option<String>,
    pub pending_host_note: Option<String>,
    /// Hosts approved for reading only.
    pub doc_hosts: Vec<String>,
    /// The admin's tracking address had a query or fragment, stored encrypted (Phase 6).
    pub has_hidden_query: bool,
}

macro_rules! view_sql {
    () => {
        "SELECT code, name, status, discovery, discovered_url,
                discovery_evidence AS evidence, discovery_rejected AS rejected_hosts,
                tracking_url, discovery_decided_at AS decided_at, build_failure,
                held_secrets, site_approved_by, domain,
                held_secrets AND site_approved_by IS DISTINCT FROM 'admin' AS confirm_needed,
                pending_host, pending_host_source,
                CASE pending_host_source WHEN 'user_link' THEN 'a user gave this link'
                                         WHEN 'agent' THEN 'the AI asked for this host' END
                    AS pending_host_note,
                doc_hosts, tracking_url_rest IS NOT NULL AS has_hidden_query
           FROM (SELECT p.*,
                        EXISTS (SELECT 1 FROM provider_credentials c
                                 WHERE c.provider_id = p.id AND c.revoked_at IS NULL
                                   AND c.held_at IS NOT NULL) AS held_secrets
                   FROM providers p) p"
    };
}

pub async fn view(pool: &PgPool, code: &str) -> Result<Option<View>, sqlx::Error> {
    sqlx::query_as::<_, View>(concat!(view_sql!(), " WHERE code = $1"))
        .bind(code)
        .fetch_optional(pool)
        .await
}

/// Couriers that search for their site or wait for an admin, and those whose held secrets
/// wait for a platform admin's confirmation, oldest first.
pub async fn pending(pool: &PgPool) -> Result<Vec<View>, sqlx::Error> {
    sqlx::query_as::<_, View>(concat!(
        view_sql!(),
        " WHERE (status = 'building' AND discovery IN ('searching', 'waiting'))
             OR (enabled AND held_secrets AND site_approved_by IS DISTINCT FROM 'admin')
             OR pending_host IS NOT NULL
          ORDER BY created_at, code LIMIT 200"
    ))
    .fetch_all(pool)
    .await
}
