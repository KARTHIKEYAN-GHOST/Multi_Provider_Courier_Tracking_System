//! People, organizations and couriers that leave (Phase 9, A17 and A23).
//!
//! - A user who leaves is disabled: their keys stop working at once, their requests move to a
//!   named colleague of the same organization (or end), and the secrets they typed and that are
//!   still held are deleted. A platform admin may disable anyone; an organization's admin the
//!   other users of their organization (never a platform admin, never themselves).
//! - An organization that leaves is disabled: its users' keys, its requests, its logins and its
//!   webhook end. Enabling it again gives back only its status (keys are issued anew).
//! - A courier that closes its tracking is retired by a platform admin, optionally naming the
//!   courier that took over: its requests say so, nothing is looked up any more.
//!
//! Each is one transaction, audited with ids only.

use serde::Serialize;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::credentials::{Audit, audit};
use crate::db::api_keys::Role;
use crate::timestamp::Timestamp;

/// Who acts: the caller's user, role and organization (none for the command line).
#[derive(Debug, Clone, Copy)]
pub struct Acting {
    pub user_id: Option<Uuid>,
    pub role: Role,
    pub organization_id: Option<Uuid>,
}

impl Acting {
    /// The `admin` command line: a platform admin without a user.
    pub fn command_line() -> Self {
        Acting {
            user_id: None,
            role: Role::Admin,
            organization_id: None,
        }
    }

    fn audit_actor(&self) -> (&'static str, Option<String>) {
        match (self.role, self.user_id) {
            (Role::Admin, None) => ("admin", Some("cli".into())),
            (Role::Admin, Some(id)) => ("admin", Some(id.to_string())),
            (_, id) => ("user", id.map(|id| id.to_string())),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Disabled {
    /// Done: how many keys were revoked, requests moved and requests ended.
    Done {
        keys_revoked: u64,
        requests_moved: u64,
        requests_cancelled: u64,
    },
    /// No such user the caller may disable (another organization's, a platform admin for an
    /// organization's admin, the caller): indistinguishable, as everywhere in the API.
    NotFound,
    /// The colleague to move the requests to is not an active user of the same organization.
    BadTransfer,
}

/// Disables a user (A23).
pub async fn disable_user(
    pool: &PgPool,
    acting: Acting,
    target: Uuid,
    transfer_to: Option<Uuid>,
) -> Result<Disabled, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let user: Option<(Role, Option<Uuid>)> =
        sqlx::query_as("SELECT role, organization_id FROM users WHERE id = $1 FOR UPDATE")
            .bind(target)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((role, organization)) = user else {
        return Ok(Disabled::NotFound);
    };
    let allowed = match acting.role {
        Role::Admin => acting.user_id != Some(target),
        Role::OrgAdmin => {
            acting.user_id != Some(target)
                && role != Role::Admin
                && organization.is_some()
                && organization == acting.organization_id
        }
        Role::OrgUser => false,
    };
    if !allowed {
        return Ok(Disabled::NotFound);
    }
    if let Some(to) = transfer_to {
        let colleague: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM users WHERE id = $1 AND id <> $2 AND status = 'active'
                             AND organization_id IS NOT NULL AND organization_id = $3)",
        )
        .bind(to)
        .bind(target)
        .bind(organization)
        .fetch_one(&mut *tx)
        .await?;
        if !colleague {
            return Ok(Disabled::BadTransfer);
        }
    }
    sqlx::query("UPDATE users SET status = 'disabled', updated_at = now() WHERE id = $1")
        .bind(target)
        .execute(&mut *tx)
        .await?;
    let keys_revoked = sqlx::query(
        "UPDATE api_keys SET revoked_at = now() WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(target)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let (requests_moved, requests_cancelled) =
        move_or_end_requests(&mut tx, target, transfer_to).await?;
    // The secrets they typed for a courier being built (Phase 3) and still held: theirs only
    // (the audit names who stored each).
    sqlx::query(
        "DELETE FROM provider_credentials c
          WHERE c.held_at IS NOT NULL AND c.origin = 'requester'
            AND EXISTS (SELECT 1 FROM audit_log l
                         WHERE l.action = 'credential.held' AND l.credential_id = c.id
                           AND l.actor_type = 'user' AND l.actor_id = $1)",
    )
    .bind(target.to_string())
    .execute(&mut *tx)
    .await?;
    let (actor_type, actor_id) = acting.audit_actor();
    audit(
        &mut tx,
        Audit {
            actor_type,
            actor_id,
            action: "user.disabled",
            allowed: true,
            details: Some(serde_json::json!({
                "user_id": target, "transfer_to": transfer_to, "keys_revoked": keys_revoked,
                "requests_moved": requests_moved, "requests_cancelled": requests_cancelled,
            })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Disabled::Done {
        keys_revoked,
        requests_moved,
        requests_cancelled,
    })
}

/// Moves a leaving user's active requests to a colleague, or ends them. A request for a
/// shipment the colleague already follows is ended instead (one subscription each).
async fn move_or_end_requests(
    conn: &mut PgConnection,
    from: Uuid,
    to: Option<Uuid>,
) -> Result<(u64, u64), sqlx::Error> {
    let moved = match to {
        Some(to) => sqlx::query(
            "UPDATE tracking_requests r SET user_id = $2, updated_at = now()
              WHERE r.user_id = $1 AND r.status = 'active'
                -- A run of a task is its user's alone (DAF Phase 13): it ends with them.
                AND NOT EXISTS (SELECT 1 FROM shipments rs
                                 WHERE rs.id = r.shipment_id AND rs.inputs IS NOT NULL)
                AND NOT EXISTS (SELECT 1 FROM tracking_requests o
                                 WHERE o.user_id = $2 AND o.shipment_id = r.shipment_id
                                   AND o.status = 'active')",
        )
        .bind(from)
        .bind(to)
        .execute(&mut *conn)
        .await?
        .rows_affected(),
        None => 0,
    };
    let cancelled = sqlx::query(
        "UPDATE tracking_requests SET status = 'cancelled', cancelled_at = now(), updated_at = now()
          WHERE user_id = $1 AND status = 'active'",
    )
    .bind(from)
    .execute(conn)
    .await?
    .rows_affected();
    Ok((moved, cancelled))
}

/// What disabling an organization did.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct OrganizationDisabled {
    pub keys_revoked: u64,
    pub requests_cancelled: u64,
    pub logins_revoked: u64,
}

/// Disables an organization by its name (A23, platform admins): its users' keys, requests,
/// logins (held ones too) and webhook end; its pending challenges expire with their lookups.
/// None when there is no such organization.
pub async fn disable_organization(
    pool: &PgPool,
    name: &str,
) -> Result<Option<OrganizationDisabled>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let Some(organization) = sqlx::query_scalar::<_, Uuid>(
        "UPDATE organizations SET status = 'disabled', updated_at = now()
          WHERE lower(name) = lower($1) RETURNING id",
    )
    .bind(name)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    let keys_revoked = sqlx::query(
        "UPDATE api_keys k SET revoked_at = now() FROM users u
          WHERE u.id = k.user_id AND u.organization_id = $1 AND k.revoked_at IS NULL",
    )
    .bind(organization)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let requests_cancelled = sqlx::query(
        "UPDATE tracking_requests r SET status = 'cancelled', cancelled_at = now(),
                updated_at = now()
           FROM users u
          WHERE u.id = r.user_id AND u.organization_id = $1 AND r.status = 'active'",
    )
    .bind(organization)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let logins_revoked = sqlx::query(
        "UPDATE provider_credentials SET revoked_at = now()
          -- Whatever its held_at: nothing of the organization's stays usable.
          WHERE organization_id = $1 AND revoked_at IS NULL",
    )
    .bind(organization)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    // Its challenges are no longer anybody's to answer.
    sqlx::query(
        "UPDATE human_interventions SET status = 'expired'
          WHERE organization_id = $1 AND status = 'pending'",
    )
    .bind(organization)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM organization_webhooks WHERE organization_id = $1")
        .bind(organization)
        .execute(&mut *tx)
        .await?;
    audit(
        &mut tx,
        Audit {
            actor_type: "admin",
            actor_id: Some("cli".into()),
            action: "organization.disabled",
            allowed: true,
            details: Some(serde_json::json!({
                "organization_id": organization, "keys_revoked": keys_revoked,
                "requests_cancelled": requests_cancelled, "logins_revoked": logins_revoked,
            })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Some(OrganizationDisabled {
        keys_revoked,
        requests_cancelled,
        logins_revoked,
    }))
}

/// Enables a disabled organization again: its status only (A23). False when there is none.
pub async fn enable_organization(pool: &PgPool, name: &str) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let id: Option<Uuid> = sqlx::query_scalar(
        "UPDATE organizations SET status = 'active', updated_at = now()
          WHERE lower(name) = lower($1) RETURNING id",
    )
    .bind(name)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(id) = id {
        audit(
            &mut tx,
            Audit {
                actor_type: "admin",
                actor_id: Some("cli".into()),
                action: "organization.enabled",
                allowed: true,
                details: Some(serde_json::json!({ "organization_id": id })),
                ..Audit::default()
            },
        )
        .await?;
    }
    tx.commit().await?;
    Ok(id.is_some())
}

/// An API key as listed: never the key, only its prefix.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct ApiKeyRow {
    pub prefix: String,
    pub user_email: String,
    pub organization: Option<String>,
    pub name: Option<String>,
    pub created_at: Timestamp,
    pub last_used_at: Option<Timestamp>,
    pub revoked_at: Option<Timestamp>,
}

/// API keys (A23): a platform admin's view holds every key (filtered by a user's email or an
/// organization's name), an organization admin's only their organization's.
pub async fn list_api_keys(
    pool: &PgPool,
    only_organization: Option<Uuid>,
    email: Option<&str>,
    organization_name: Option<&str>,
) -> Result<Vec<ApiKeyRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT k.prefix, u.email AS user_email, o.name AS organization, k.name, k.created_at,
                k.last_used_at, k.revoked_at
           FROM api_keys k
           JOIN users u ON u.id = k.user_id
           LEFT JOIN organizations o ON o.id = u.organization_id
          WHERE ($1::uuid IS NULL OR u.organization_id = $1)
            AND ($2::text IS NULL OR lower(u.email) = lower($2))
            AND ($3::text IS NULL OR lower(o.name) = lower($3))
          ORDER BY k.created_at DESC, k.prefix
          LIMIT 1000",
    )
    .bind(only_organization)
    .bind(email)
    .bind(organization_name)
    .fetch_all(pool)
    .await
}

/// A user's id by email.
pub async fn user_by_email(pool: &PgPool, email: &str) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM users WHERE lower(email) = lower($1)")
        .bind(email)
        .fetch_optional(pool)
        .await
}

#[derive(Debug, PartialEq, Eq)]
pub enum Retired {
    Done {
        requests_ended: u64,
    },
    UnknownCourier,
    /// The successor is not another known courier.
    BadSuccessor,
}

/// Retires a courier that closed its tracking (A17, platform admins): switched off, its active
/// requests' lookups ended (the requests stay readable and say "<courier> has closed its
/// tracking", naming the successor), its shipments archived (one with a lookup still running is
/// archived by retention later), and the secrets requesters typed for it and still held deleted.
pub async fn retire_provider(
    pool: &PgPool,
    acting: Acting,
    code: &str,
    successor: Option<&str>,
    reason: Option<&str>,
) -> Result<Retired, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let Some(provider_id) =
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM providers WHERE code = $1 FOR UPDATE")
            .bind(code)
            .fetch_optional(&mut *tx)
            .await?
    else {
        return Ok(Retired::UnknownCourier);
    };
    let successor_id = match successor {
        None => None,
        Some(successor) => {
            let found: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM providers WHERE code = $1 AND id <> $2 AND retired_at IS NULL",
            )
            .bind(successor)
            .bind(provider_id)
            .fetch_optional(&mut *tx)
            .await?;
            match found {
                Some(id) => Some(id),
                None => return Ok(Retired::BadSuccessor),
            }
        }
    };
    sqlx::query(
        "UPDATE providers SET enabled = false, retired_at = now(), successor_id = $2,
                              updated_at = now()
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(successor_id)
    .execute(&mut *tx)
    .await?;
    // The requests stay readable (a cancelled one is nobody's to see): their stage now says
    // the courier closed its tracking and names its successor. Nothing is looked up for them.
    let requests_ended: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM tracking_requests r JOIN shipments s ON s.id = r.shipment_id
          WHERE s.provider_id = $1 AND r.status = 'active'",
    )
    .bind(provider_id)
    .fetch_one(&mut *tx)
    .await?;
    let requests_ended = requests_ended as u64;
    sqlx::query(
        "UPDATE shipments s SET archived_at = now(), next_poll_at = NULL
          WHERE s.provider_id = $1 AND s.archived_at IS NULL
            AND NOT EXISTS (SELECT 1 FROM tracking_jobs j
                             WHERE j.shipment_id = s.id AND j.completed_at IS NULL)",
    )
    .bind(provider_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE shipments SET next_poll_at = NULL WHERE provider_id = $1")
        .bind(provider_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM provider_credentials WHERE provider_id = $1 AND held_at IS NOT NULL")
        .bind(provider_id)
        .execute(&mut *tx)
        .await?;
    let (actor_type, actor_id) = acting.audit_actor();
    let reason: Option<String> = reason.map(|r| crate::text::shown(r).chars().take(200).collect());
    audit(
        &mut tx,
        Audit {
            actor_type,
            actor_id,
            action: "provider.retired",
            allowed: true,
            provider_id: Some(provider_id),
            details: Some(serde_json::json!({
                "code": code, "successor": successor, "reason": reason,
                "requests_ended": requests_ended,
            })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Retired::Done { requests_ended })
}
