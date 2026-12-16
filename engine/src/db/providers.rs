use crate::timestamp::Timestamp;
use serde::Serialize;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::domain::TrackingMethod;

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct ProviderView {
    pub code: String,
    pub name: String,
    /// `None` while the AI has not built the adapter yet (Phase 13).
    pub tracking_method: Option<TrackingMethod>,
    /// building, live, failed (Phase 12) or no_online_tracking (Phase 7.1).
    pub status: String,
    /// For a courier added by its name only (Phase 1): searching (its site is searched for),
    /// waiting (a platform admin approves the site found) or approved. Left out otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discovery: Option<String>,
    // Platform admins only (NULL for everybody else, and then left out): why a courier has no
    // online tracking and when it is looked at again, and the automatic build rounds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_tracking_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recheck_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_round: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_round_at: Option<Timestamp>,
}

// Who sees a courier (bug fixes 4c4): a switched-off one, nobody (it is as unknown as one that
// never existed); a live one, everybody; one being built or whose build failed, only the
// organization that added it, and everybody when the platform added it. $1 is the
// organization (NULL for none). A platform admin sees every courier switched on.
macro_rules! visible_to {
    () => {
        "p.enabled AND (p.status = 'live' OR p.added_by_organization IS NULL
                        OR p.added_by_organization = $1)"
    };
}

/// The couriers `organization` sees (`everything`: a platform admin), by code, after `after`,
/// at most `limit`.
pub async fn list_visible(
    pool: &PgPool,
    organization: Option<Uuid>,
    everything: bool,
    after: Option<&str>,
    limit: i64,
) -> Result<Vec<ProviderView>, sqlx::Error> {
    sqlx::query_as::<_, ProviderView>(concat!(
        "SELECT p.code, p.name, p.tracking_method, p.status, p.discovery,
                CASE WHEN $4 THEN p.no_tracking_reason END AS no_tracking_reason,
                CASE WHEN $4 THEN p.recheck_at END AS recheck_at,
                CASE WHEN $4 THEN p.build_round END AS build_round,
                CASE WHEN $4 THEN p.next_round_at END AS next_round_at
           FROM providers p
          WHERE p.kind = 'courier' AND (($4 AND p.enabled) OR ",
        visible_to!(),
        ") AND ($2::text IS NULL OR p.code > $2) ORDER BY p.code LIMIT $3"
    ))
    .bind(organization)
    .bind(after)
    .bind(limit)
    .bind(everything)
    .fetch_all(pool)
    .await
}

/// Whether `organization` sees the courier `code` (see `visible_to!`).
pub async fn is_visible(
    pool: &PgPool,
    code: &str,
    organization: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(concat!(
        "SELECT EXISTS (SELECT 1 FROM providers p WHERE p.code = $2 AND ",
        visible_to!(),
        ")"
    ))
    .bind(organization)
    .bind(code)
    .fetch_one(pool)
    .await
}

/// Everything needed to dispatch a job for a provider: the provider's limits and the
/// adapter that serves it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DispatchTarget {
    pub provider_id: Uuid,
    pub provider_code: String,
    pub adapter_id: Uuid,
    pub adapter_key: String,
    pub timeout_ms: i32,
    pub queue_wait_max_ms: i32,
    pub max_attempts: i32,
    pub requires_credential: bool,
    /// none, optional or required (Phase 6); `requires_credential` mirrors `required`.
    pub credential_mode: String,
    /// What the courier asks its customers for (api_key, username ...), when known.
    pub credential_kinds: Vec<String>,
    /// Minimum time between two dispatches to this provider; 0 means no limit.
    pub min_dispatch_interval_ms: i32,
    /// The credential this lookup uses: the platform's own login (no organization) as read,
    /// or, after [`scoped`], the login of the organization the shipment belongs to.
    pub credential_id: Option<Uuid>,
    /// The courier refused that login (AUTH_INVALID). Trying it again would only be refused
    /// again, and repeated failed sign-ins can lock the account, so the provider waits for a
    /// new login (migration 0024).
    pub credential_refused: bool,
    /// A repair of the adapter is waiting, under way, or proposed in a pull request that is
    /// not merged yet (or was merged and its fix is not seen working yet). Its lookups would
    /// fail one by one on the broken adapter, so no lookup is started until the fix can be in
    /// service (see `REPAIR_PAUSE_HOURS`).
    pub under_repair: bool,
    /// The provider and the adapter are switched on. Always true for a target found by code
    /// or provider; a job that already exists may point at one switched off since.
    pub enabled: bool,
}

impl DispatchTarget {
    /// Why a new job must not be created for this provider right now, if there is a reason.
    pub fn blocked_reason(&self) -> Option<&'static str> {
        if self.requires_credential && self.credential_id.is_none() {
            return Some("no credential is stored for this provider");
        }
        if self.login_refused() {
            return Some("the courier refused the stored login; a new one must be stored");
        }
        None
    }

    /// Whether the login this lookup would use was refused by the courier.
    pub fn login_refused(&self) -> bool {
        self.requires_credential && self.credential_id.is_some() && self.credential_refused
    }

    /// The login reference a job carries: never a refused one. A courier that needs a login
    /// is blocked before (`blocked_reason`); one where it is optional is looked up without it
    /// instead of signing in again with a password the courier refused (bug fixes 4c1).
    pub fn credential_ref(&self) -> Option<Uuid> {
        self.credential_id.filter(|_| !self.credential_refused)
    }
}

/// The access scope of a lookup made by a user of `organization`: `org:<id>` when the
/// organization has its own login for the provider, otherwise `public` (shared by everyone,
/// with the platform's login if the provider needs one). A secret a requester of the
/// organization gave, still held, makes it `org:<id>` too: the lookup will use it once
/// released, and must never have shared a shipment with other organizations (critique H3).
pub async fn scope_for(
    conn: &mut PgConnection,
    provider_id: Uuid,
    organization: Option<Uuid>,
) -> Result<String, sqlx::Error> {
    let Some(organization) = organization else {
        return Ok("public".into());
    };
    let own: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM provider_credentials
                         WHERE provider_id = $1 AND organization_id = $2 AND revoked_at IS NULL
                           -- In use, or a requester's held one (see above).
                           AND (held_at IS NULL OR origin = 'requester'))",
    )
    .bind(provider_id)
    .bind(organization)
    .fetch_one(conn)
    .await?;
    Ok(if own {
        format!("org:{organization}")
    } else {
        "public".into()
    })
}

/// The organization an access scope belongs to (`org:<id>`), if any.
pub fn scope_organization(scope: &str) -> Option<Uuid> {
    scope
        .strip_prefix("org:")
        .and_then(|id| Uuid::parse_str(id).ok())
}

/// Whether a shipment's scope keeps its data to one organization or user: its own login's
/// shipment (`org:`) or a phone number or e-mail given as the number (`priv:`, Phase 9 A16).
/// A `priv:` scope is never an organization's login scope (`scope_organization` gives None):
/// its lookups use the platform's login, as a public shipment's do.
pub fn scope_is_private(scope: &str) -> bool {
    scope.starts_with("org:") || scope.starts_with("priv:")
}

/// Points the target at the login of the shipment's organization when the shipment's lookups
/// are made with that organization's own login. Without one in use, the target has no
/// credential, so a provider that needs one is blocked rather than using someone else's.
pub async fn scoped(
    conn: &mut PgConnection,
    mut target: DispatchTarget,
    shipment_id: Uuid,
) -> Result<DispatchTarget, sqlx::Error> {
    let scope: String = sqlx::query_scalar("SELECT access_scope FROM shipments WHERE id = $1")
        .bind(shipment_id)
        .fetch_one(&mut *conn)
        .await?;
    if let Some(organization) = scope_organization(&scope) {
        let own: Option<(Uuid, bool)> = sqlx::query_as(
            "SELECT id, refused_at IS NOT NULL FROM provider_credentials
              WHERE provider_id = $1 AND organization_id = $2 AND revoked_at IS NULL
                AND held_at IS NULL AND unreadable_at IS NULL",
        )
        .bind(target.provider_id)
        .bind(organization)
        .fetch_optional(conn)
        .await?;
        target.credential_id = own.map(|(id, _)| id);
        target.credential_refused = own.is_some_and(|(_, refused)| refused);
    }
    Ok(target)
}

/// A provider by code without its adapter: whether it exists, and where it stands.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ProviderState {
    pub id: Uuid,
    pub status: String,
    pub enabled: bool,
    pub build_failure: Option<String>,
    /// Its build stopped because the courier refused the stored login (migration 0024).
    pub waiting_for_login: bool,
    /// The organization that added it; none when the platform did.
    pub added_by_organization: Option<Uuid>,
    /// What its build asked for when it paused for a login (Phase 6).
    pub credential_kinds: Vec<String>,
    /// Some adapter row exists for it (switched on or off): a live courier without one is
    /// built when a request names it (Phase 7.5).
    pub has_adapter: bool,
    /// Its failed build starts again by itself then (Phase 7.4).
    pub next_round_at: Option<Timestamp>,
}

impl ProviderState {
    /// Whether `organization` may see this courier while it has no adapter (`visible_to!`).
    pub fn visible_to(&self, organization: Option<Uuid>) -> bool {
        self.enabled
            && (self.status == "live"
                || self.added_by_organization.is_none()
                || self.added_by_organization == organization)
    }
}

pub async fn state_by_code(
    conn: &mut PgConnection,
    code: &str,
) -> Result<Option<ProviderState>, sqlx::Error> {
    sqlx::query_as::<_, ProviderState>(
        "SELECT id, status, enabled, build_failure, waiting_for_login, added_by_organization,
                credential_kinds,
                EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = providers.id) AS has_adapter,
                next_round_at
           FROM providers WHERE code = $1 AND kind = 'courier'",
    )
    .bind(code)
    .fetch_optional(conn)
    .await
}

/// A repair waiting for or in the hands of the repair service pauses its provider for at most
/// this long: a task nobody works on (the service is not running) must not keep a courier
/// switched off for ever. A repair proposed in a pull request pauses it until the pull request
/// is merged or closed, however long the review takes (the owner's choice, bug fixes 2). The
/// same numbers are written in `dispatch_target_select`.
pub const REPAIR_PAUSE_HOURS: i64 = 6;
/// After its pull request is merged, lookups stay held until the fix is seen working: a lookup
/// made with a version first seen after the merge succeeds (`repairs::verify`; canary lookups
/// go through meanwhile, `repairs::send_canaries`). Before (Review_1), they started again 15
/// minutes after the merge, deployed or not. A fix not verified this long after its merge is
/// given up on (`repairs::expire_verifications`): lookups start again and a person is told.
/// The same number is written in `dispatch_target_select`.
pub const VERIFY_WAIT_HOURS: i64 = 6;

// Every SQL string in the Engine is a compile-time constant; shared fragments use macros.
macro_rules! dispatch_target_select {
    () => {
        "SELECT p.id AS provider_id, p.code AS provider_code, a.id AS adapter_id, a.key AS adapter_key,
                p.timeout_ms, p.queue_wait_max_ms, p.max_attempts,
                p.requires_credential, p.credential_mode, p.credential_kinds,
                p.min_dispatch_interval_ms,
                c.id AS credential_id, c.refused_at IS NOT NULL AS credential_refused,
                EXISTS (SELECT 1 FROM repair_tasks t
                        WHERE t.adapter_key = a.key AND t.kind = 'repair'
                          -- A repair the monitor opened for one stopped lookup (DAF
                          -- Phase 9) holds nobody until it proposes a fix.
                          AND ((t.status IN ('pending', 'running') AND NOT t.request ? 'handoff_job'
                                AND t.created_at > clock_timestamp() - interval '6 hours')
                            OR (t.status = 'published'
                                AND (t.merged_at IS NULL
                                     -- A task's runs are its users' own to start: the fix
                                     -- is seen working by the next one (DAF Phase 14).
                                     OR (t.verification IS NULL AND p.kind = 'courier'
                                         AND t.merged_at > clock_timestamp() - interval '6 hours')))))
                    AS under_repair,
                p.enabled AND a.enabled AS enabled
         FROM providers p
         JOIN adapters a ON a.provider_id = p.id
         LEFT JOIN provider_credentials c ON c.provider_id = p.id AND c.revoked_at IS NULL
                                           AND c.held_at IS NULL AND c.organization_id IS NULL
                                           -- One that cannot be decrypted is as good as
                                           -- none (DAF Phase 18).
                                           AND c.unreadable_at IS NULL
                                           -- A task that did not declare a login asks its
                                           -- person: only their own organization's login
                                           -- answers for them, never the platform's.
                                           AND (p.kind = 'courier' OR p.requires_credential)"
    };
}

/// A courier's (a general task is run by `services::tasks`, never tracked).
pub async fn dispatch_target_by_code(
    conn: &mut PgConnection,
    code: &str,
) -> Result<Option<DispatchTarget>, sqlx::Error> {
    sqlx::query_as::<_, DispatchTarget>(concat!(
        dispatch_target_select!(),
        " WHERE p.enabled AND a.enabled AND p.kind = 'courier' AND p.code = $1
          ORDER BY a.key LIMIT 1"
    ))
    .bind(code)
    .fetch_optional(conn)
    .await
}

pub async fn dispatch_target_by_id(
    conn: &mut PgConnection,
    provider_id: Uuid,
) -> Result<Option<DispatchTarget>, sqlx::Error> {
    sqlx::query_as::<_, DispatchTarget>(concat!(
        dispatch_target_select!(),
        " WHERE p.enabled AND a.enabled AND p.id = $1 ORDER BY a.key LIMIT 1"
    ))
    .bind(provider_id)
    .fetch_optional(conn)
    .await
}

/// The target of a job that already exists (retries and resumes). The job keeps the adapter
/// it was created with, even if the provider has been disabled since: `enabled` says so, and
/// the caller must check it and `blocked_reason` as a new lookup would (bug fixes 2, item 2).
pub async fn dispatch_target_by_adapter(
    conn: &mut PgConnection,
    adapter_id: Uuid,
) -> Result<Option<DispatchTarget>, sqlx::Error> {
    sqlx::query_as::<_, DispatchTarget>(concat!(dispatch_target_select!(), " WHERE a.id = $1"))
        .bind(adapter_id)
        .fetch_optional(conn)
        .await
}

/// Locks the rate-limit rows of these providers, always in the order of their IDs, for the
/// rest of the transaction. A scheduler batch calls it before handling any job: batches that
/// reserved dispatch slots in job order locked providers in different orders and could
/// deadlock each other (bug fixes 2, item 8). Providers without a rate limit are not locked.
pub async fn lock_in_order(conn: &mut PgConnection, providers: &[Uuid]) -> Result<(), sqlx::Error> {
    if providers.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "SELECT 1 FROM providers WHERE id = ANY($1) AND min_dispatch_interval_ms > 0
          ORDER BY id FOR UPDATE",
    )
    .bind(providers)
    .execute(conn)
    .await?;
    Ok(())
}

/// Rate limiting: reserves the next free dispatch slot of a provider and returns it.
///
/// Slots are `min_dispatch_interval_ms` apart. The provider row is locked while the slot is
/// taken, so concurrent dispatches (from any number of Engine instances) each get their own
/// slot. The caller publishes its message no earlier than the returned time.
pub async fn reserve_dispatch_slot(
    conn: &mut PgConnection,
    provider_id: Uuid,
    now: Timestamp,
) -> Result<Timestamp, sqlx::Error> {
    sqlx::query_scalar::<_, Timestamp>(
        "UPDATE providers
         SET next_dispatch_at = GREATEST(COALESCE(next_dispatch_at, $2), $2)
                                + min_dispatch_interval_ms * interval '1 millisecond'
         WHERE id = $1
         RETURNING next_dispatch_at - min_dispatch_interval_ms * interval '1 millisecond'",
    )
    .bind(provider_id)
    .bind(now)
    .fetch_one(conn)
    .await
}

/// Applies ENABLE_DUMMY_PROVIDER: switches every test provider on or off. Returns how many
/// providers changed.
pub async fn set_test_providers_enabled(pool: &PgPool, enabled: bool) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE providers SET enabled = $1, updated_at = now() WHERE is_test AND enabled <> $1",
    )
    .bind(enabled)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod pause_tests {
    use super::*;

    /// The pause's hours are written in the SQL (a compile-time constant); they must be the
    /// constants' (Review_1 part 3a: they had drifted apart unnoticed before).
    #[test]
    fn the_sql_pauses_as_long_as_the_constants_say() {
        let sql = dispatch_target_select!();
        assert_eq!(
            REPAIR_PAUSE_HOURS, VERIFY_WAIT_HOURS,
            "update the test and the SQL"
        );
        assert_eq!(
            sql.matches(&format!("interval '{REPAIR_PAUSE_HOURS} hours'"))
                .count(),
            2,
            "both the waiting repair and the unverified fix"
        );
        assert!(!sql.contains("minutes'"));
    }
}
