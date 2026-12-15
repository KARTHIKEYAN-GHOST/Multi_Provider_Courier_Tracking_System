//! Provider credentials: storing them encrypted and handing them to a worker for one job.
//!
//! Secrets never travel through RabbitMQ. A `job.track` message carries only an opaque
//! `credential_ref`; the worker exchanges it for the secret over the Engine's internal HTTP
//! API. That exchange is allowed only for a worker whose token belongs to the job's adapter,
//! and only while the named attempt of the job is in flight. Every exchange, allowed or
//! denied, is written to the audit log — without the secret.

use std::future::Future;

use crate::timestamp::Timestamp;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::crypto::{CryptoError, MasterKey, Sealed};
use super::worker_tokens::WorkerIdentity;

/// A secret is a small JSON object of named text values, e.g. `{"api_key": "..."}`.
pub type SecretFields = Map<String, Value>;

pub const MAX_SECRET_BYTES: usize = 8192;
const MAX_SECRET_FIELDS: usize = 20;

#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error("unknown provider")]
    UnknownProvider,
    #[error("invalid secret: {0}")]
    InvalidSecret(&'static str),
    /// A label is shown in listings: control characters there could rewrite an
    /// administrator's terminal (bug fixes 6c).
    #[error("invalid label: {0}")]
    InvalidLabel(&'static str),
    /// A task that asks each person to sign in must not sign everybody in with one account of
    /// the platform (review of DAF Phase 18).
    #[error(
        "this task asks each person to sign in, so it takes no login for everybody: an organization's admin stores the organization's own"
    )]
    OnlyAnOrganizations,
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// Where secrets are kept. The Engine's own implementation is [`PgSecretStore`]; an external
/// secrets manager (for example Vault) can replace it by implementing this trait.
pub trait SecretStore: Send + Sync {
    /// Stores a secret under the given credential ID: an organization's own login when
    /// `organization` is set, the platform's otherwise. `held`: what a requester typed with a
    /// tracking request (Phase 3). It is stored held from the first moment (`origin =
    /// 'requester'`, `held_at` set) in the same statement, so no reader can ever see it usable
    /// before a platform admin approves the courier's site (`release_held`).
    #[allow(clippy::too_many_arguments)]
    fn put(
        &self,
        conn: &mut PgConnection,
        credential_id: Uuid,
        provider_id: Uuid,
        organization: Option<Uuid>,
        label: &str,
        secret: &SecretFields,
        held: bool,
    ) -> impl Future<Output = Result<(), CredentialError>> + Send;

    /// Encrypts a short text that is no login, bound to `context` (Phase 6: the hidden part of
    /// a courier's tracking address).
    fn seal_text(&self, plaintext: &[u8], context: &[u8]) -> Sealed;

    /// Decrypts what `seal_text` sealed with the same `context`.
    fn open_text(&self, sealed: &Sealed, context: &[u8]) -> Result<Vec<u8>, CryptoError>;

    /// Reads a secret back. `None` if the credential does not exist, is revoked or is held.
    fn get(
        &self,
        conn: &mut PgConnection,
        credential_id: Uuid,
    ) -> impl Future<Output = Result<Option<SecretFields>, CredentialError>> + Send;

    /// Reads a held secret back (`None` if it is not held, or revoked). Only for merging a
    /// requester's new secret with the one it replaces (`hold_in`) and for the link of a
    /// link-only row (`link_for_repair`): never for a lookup's login.
    fn get_held(
        &self,
        conn: &mut PgConnection,
        credential_id: Uuid,
    ) -> impl Future<Output = Result<Option<SecretFields>, CredentialError>> + Send;
}

/// Secrets in PostgreSQL, envelope-encrypted with the master key from the environment.
#[derive(Clone, Debug)]
pub struct PgSecretStore {
    master: MasterKey,
}

/// Ties a ciphertext to its row: it cannot be decrypted after being copied to another one.
pub(crate) fn binding(credential_id: Uuid, provider_id: Uuid) -> Vec<u8> {
    format!("credential:{credential_id}:provider:{provider_id}").into_bytes()
}

#[derive(sqlx::FromRow)]
struct StoredSecret {
    provider_id: Uuid,
    key_version: i32,
    wrapped_key: Vec<u8>,
    key_nonce: Vec<u8>,
    ciphertext: Vec<u8>,
    nonce: Vec<u8>,
}

impl PgSecretStore {
    pub fn new(master: MasterKey) -> Self {
        PgSecretStore { master }
    }

    /// The master key, for other data encrypted the same way (answers to challenges).
    pub fn master(&self) -> &MasterKey {
        &self.master
    }
}

impl SecretStore for PgSecretStore {
    fn seal_text(&self, plaintext: &[u8], context: &[u8]) -> Sealed {
        self.master.seal(plaintext, context)
    }

    fn open_text(&self, sealed: &Sealed, context: &[u8]) -> Result<Vec<u8>, CryptoError> {
        self.master.open(sealed, context)
    }

    async fn put(
        &self,
        conn: &mut PgConnection,
        credential_id: Uuid,
        provider_id: Uuid,
        organization: Option<Uuid>,
        label: &str,
        secret: &SecretFields,
        held: bool,
    ) -> Result<(), CredentialError> {
        let plaintext = serde_json::to_vec(secret).expect("a JSON map always serializes");
        let sealed = self
            .master
            .seal(&plaintext, &binding(credential_id, provider_id));
        sqlx::query(
            "INSERT INTO provider_credentials
                 (id, provider_id, label, key_version, wrapped_key, key_nonce, ciphertext, nonce,
                  organization_id, origin, held_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9,
                     CASE WHEN $10 THEN 'requester' ELSE 'admin' END,
                     CASE WHEN $10 THEN now() END)",
        )
        .bind(credential_id)
        .bind(provider_id)
        .bind(label)
        .bind(sealed.key_version)
        .bind(&sealed.wrapped_key)
        .bind(sealed.key_nonce.as_slice())
        .bind(&sealed.ciphertext)
        .bind(sealed.nonce.as_slice())
        .bind(organization)
        .bind(held)
        .execute(conn)
        .await?;
        Ok(())
    }

    async fn get(
        &self,
        conn: &mut PgConnection,
        credential_id: Uuid,
    ) -> Result<Option<SecretFields>, CredentialError> {
        self.open_row(conn, credential_id, false).await
    }

    async fn get_held(
        &self,
        conn: &mut PgConnection,
        credential_id: Uuid,
    ) -> Result<Option<SecretFields>, CredentialError> {
        self.open_row(conn, credential_id, true).await
    }
}

impl PgSecretStore {
    /// Decrypts an unrevoked row that is held (`held`) or in use (not `held`).
    async fn open_row(
        &self,
        conn: &mut PgConnection,
        credential_id: Uuid,
        held: bool,
    ) -> Result<Option<SecretFields>, CredentialError> {
        let Some(row) = sqlx::query_as::<_, StoredSecret>(
            "SELECT provider_id, key_version, wrapped_key, key_nonce, ciphertext, nonce
             FROM provider_credentials
             WHERE id = $1 AND revoked_at IS NULL AND (held_at IS NOT NULL) = $2",
        )
        .bind(credential_id)
        .bind(held)
        .fetch_optional(conn)
        .await?
        else {
            return Ok(None);
        };
        let sealed = Sealed {
            key_version: row.key_version,
            wrapped_key: row.wrapped_key,
            key_nonce: row.key_nonce.try_into().map_err(|_| CryptoError::Decrypt)?,
            ciphertext: row.ciphertext,
            nonce: row.nonce.try_into().map_err(|_| CryptoError::Decrypt)?,
        };
        let plaintext = self
            .master
            .open(&sealed, &binding(credential_id, row.provider_id))?;
        let secret = serde_json::from_slice(&plaintext).map_err(|_| CryptoError::Decrypt)?;
        Ok(Some(secret))
    }
}

/// Ties the hidden part of a courier's tracking address to its row (Phase 6), like `binding`.
pub(crate) fn provider_binding(provider_id: Uuid) -> Vec<u8> {
    format!("provider:{provider_id}:tracking_url_rest").into_bytes()
}

/// Stores the query and fragment of an admin's tracking address encrypted on the courier's row
/// (Phase 6: they were stored plain and shown to the model). Empty `rest` clears it. Same
/// envelope as a login; the crypto stays in this module.
pub(crate) async fn seal_for_provider(
    conn: &mut PgConnection,
    store: &impl SecretStore,
    provider_id: Uuid,
    rest: &str,
) -> Result<(), sqlx::Error> {
    if rest.is_empty() {
        sqlx::query(
            "UPDATE providers SET tracking_url_rest = NULL, tracking_url_rest_nonce = NULL,
                                  tracking_url_rest_key = NULL, tracking_url_rest_key_nonce = NULL,
                                  tracking_url_rest_key_version = NULL
              WHERE id = $1",
        )
        .bind(provider_id)
        .execute(conn)
        .await?;
        return Ok(());
    }
    let sealed = store.seal_text(rest.as_bytes(), &provider_binding(provider_id));
    sqlx::query(
        "UPDATE providers SET tracking_url_rest = $2, tracking_url_rest_nonce = $3,
                              tracking_url_rest_key = $4, tracking_url_rest_key_nonce = $5,
                              tracking_url_rest_key_version = $6
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(&sealed.ciphertext)
    .bind(sealed.nonce.as_slice())
    .bind(&sealed.wrapped_key)
    .bind(sealed.key_nonce.as_slice())
    .bind(sealed.key_version)
    .execute(conn)
    .await?;
    Ok(())
}

/// The hidden part of a courier's tracking address, decrypted; None when there is none.
pub(crate) async fn open_for_provider(
    conn: &mut PgConnection,
    store: &impl SecretStore,
    provider_id: Uuid,
) -> Result<Option<String>, CredentialError> {
    type Row = (
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<i32>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT tracking_url_rest, tracking_url_rest_nonce, tracking_url_rest_key,
                tracking_url_rest_key_nonce, tracking_url_rest_key_version
           FROM providers WHERE id = $1",
    )
    .bind(provider_id)
    .fetch_optional(conn)
    .await?;
    let Some((Some(ciphertext), Some(nonce), Some(wrapped_key), Some(key_nonce), Some(version))) =
        row
    else {
        return Ok(None);
    };
    let sealed = Sealed {
        key_version: version,
        wrapped_key,
        key_nonce: key_nonce.try_into().map_err(|_| CryptoError::Decrypt)?,
        ciphertext,
        nonce: nonce.try_into().map_err(|_| CryptoError::Decrypt)?,
    };
    let plain = store.open_text(&sealed, &provider_binding(provider_id))?;
    Ok(Some(
        String::from_utf8(plain).map_err(|_| CryptoError::Decrypt)?,
    ))
}

/// A requester's whole link (`link_full`, Phase 3) is stored with the secrets they typed, but
/// it is never a login (Phase 6): a worker and a build get the login without it. The build
/// fetches it on its own (`/internal/v1/repair-tasks/{id}/link`).
pub(crate) fn without_link(mut secret: SecretFields) -> SecretFields {
    secret.remove("link_full");
    secret
}

/// Checks the shape of a secret before it is stored.
/// A login's label: 1 to 100 characters, none of them a control character or one that
/// reorders text (bug fixes 6c).
pub fn validate_label(label: &str) -> Result<(), CredentialError> {
    if label.is_empty() || label.chars().count() > 100 {
        return Err(CredentialError::InvalidLabel("1 to 100 characters"));
    }
    if label.chars().any(crate::text::unsafe_to_show) {
        return Err(CredentialError::InvalidLabel(
            "no control characters or text-direction marks",
        ));
    }
    Ok(())
}

pub fn validate_secret(secret: &SecretFields) -> Result<(), CredentialError> {
    let is_name = |name: &str| {
        let mut chars = name.chars();
        chars.next().is_some_and(|c| c.is_ascii_lowercase())
            && name.len() <= 50
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    if secret.is_empty() {
        return Err(CredentialError::InvalidSecret("it has no fields"));
    }
    if secret.len() > MAX_SECRET_FIELDS {
        return Err(CredentialError::InvalidSecret("it has too many fields"));
    }
    if !secret.keys().all(|name| is_name(name)) {
        return Err(CredentialError::InvalidSecret(
            "field names must be lowercase letters, digits and underscores",
        ));
    }
    if !secret
        .values()
        .all(|v| v.as_str().is_some_and(|s| !s.is_empty()))
    {
        return Err(CredentialError::InvalidSecret(
            "every field must be non-empty text",
        ));
    }
    if serde_json::to_vec(secret).map_or(true, |bytes| bytes.len() > MAX_SECRET_BYTES) {
        return Err(CredentialError::InvalidSecret("it is too large"));
    }
    Ok(())
}

/// One audit-log entry. Never give it a secret.
/// Who stores or takes back a login: the kind of actor for the audit log ("admin", "user",
/// ...) and, for a user, which one (bug fixes 4c1). The command line has no user.
#[derive(Debug, Clone, Copy)]
pub struct Actor<'a> {
    pub kind: &'a str,
    pub user_id: Option<Uuid>,
}

impl<'a> Actor<'a> {
    pub fn admin_cli() -> Self {
        Actor {
            kind: "admin",
            user_id: None,
        }
    }
}

pub struct Audit<'a> {
    pub actor_type: &'a str,
    pub actor_id: Option<String>,
    pub action: &'a str,
    pub allowed: bool,
    pub reason: Option<&'a str>,
    pub provider_id: Option<Uuid>,
    pub credential_id: Option<Uuid>,
    pub job_id: Option<Uuid>,
    pub attempt: Option<i32>,
    pub details: Option<Value>,
}

impl Default for Audit<'_> {
    fn default() -> Self {
        Audit {
            actor_type: "engine",
            actor_id: None,
            action: "",
            allowed: true,
            reason: None,
            provider_id: None,
            credential_id: None,
            job_id: None,
            attempt: None,
            details: None,
        }
    }
}

pub async fn audit(conn: &mut PgConnection, entry: Audit<'_>) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (id, actor_type, actor_id, action, outcome, reason, provider_id,
                                credential_id, job_id, attempt, details)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(Uuid::now_v7())
    .bind(entry.actor_type)
    .bind(entry.actor_id)
    .bind(entry.action)
    .bind(if entry.allowed { "allowed" } else { "denied" })
    .bind(entry.reason)
    .bind(entry.provider_id)
    .bind(entry.credential_id)
    .bind(entry.job_id)
    .bind(entry.attempt)
    .bind(entry.details)
    .execute(conn)
    .await?;
    Ok(())
}

/// Stores the platform's credential for a provider (used by everyone without their own),
/// replacing (revoking) the one in use. Returns the new ID.
pub async fn set_credential(
    pool: &PgPool,
    store: &impl SecretStore,
    provider_code: &str,
    label: &str,
    secret: &SecretFields,
) -> Result<Uuid, CredentialError> {
    set_credential_for(
        pool,
        store,
        provider_code,
        label,
        secret,
        None,
        Actor::admin_cli(),
    )
    .await
}

/// Stores a credential for a provider: an organization's own login (`organization` set), or
/// the platform's. Replaces (revokes) the one of the same owner in use, a refused one too, so
/// lookups with it go on. A courier whose build waited for a new login is built again.
/// Returns the new ID.
pub async fn set_credential_for(
    pool: &PgPool,
    store: &impl SecretStore,
    provider_code: &str,
    label: &str,
    secret: &SecretFields,
    organization: Option<Uuid>,
    actor: Actor<'_>,
) -> Result<Uuid, CredentialError> {
    let mut tx = pool.begin().await?;
    let (credential_id, resumed) = set_credential_in(
        &mut tx,
        store,
        provider_code,
        label,
        secret,
        organization,
        actor,
    )
    .await?;
    tx.commit().await?;
    if resumed && let Err(error) = super::onboarding::open_build_tasks(pool).await {
        // The background loop opens it within a minute anyway.
        tracing::warn!(%error, "could not open the build task right away");
    }
    Ok(credential_id)
}

/// `set_credential_for` inside the caller's transaction. Returns the credential and whether a
/// courier build that waited for a login may go on. Adding a courier stores its login in the
/// same transaction as the courier, so a build task is never opened in between without it.
pub(crate) async fn set_credential_in(
    tx: &mut PgConnection,
    store: &impl SecretStore,
    provider_code: &str,
    label: &str,
    secret: &SecretFields,
    organization: Option<Uuid>,
    actor: Actor<'_>,
) -> Result<(Uuid, bool), CredentialError> {
    validate_secret(secret)?;
    validate_label(label)?;
    // Locking the provider row serializes two simultaneous replacements.
    let provider_id =
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM providers WHERE code = $1 FOR UPDATE")
            .bind(provider_code)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(CredentialError::UnknownProvider)?;
    if organization.is_none() {
        let asks_each_person: bool = sqlx::query_scalar(
            "SELECT kind = 'task' AND NOT requires_credential FROM providers WHERE id = $1",
        )
        .bind(provider_id)
        .fetch_one(&mut *tx)
        .await?;
        if asks_each_person {
            return Err(CredentialError::OnlyAnOrganizations);
        }
    }
    sqlx::query(
        "UPDATE provider_credentials SET revoked_at = now()
          WHERE provider_id = $1 AND revoked_at IS NULL AND held_at IS NULL
            AND organization_id IS NOT DISTINCT FROM $2",
    )
    .bind(provider_id)
    .bind(organization)
    .execute(&mut *tx)
    .await?;
    let credential_id = Uuid::now_v7();
    store
        .put(
            &mut *tx,
            credential_id,
            provider_id,
            organization,
            label,
            secret,
            false,
        )
        .await?;
    audit(
        &mut *tx,
        Audit {
            actor_type: actor.kind,
            // Which user stored it (bug fixes 4c1); none for the command line.
            actor_id: actor.user_id.map(|id| id.to_string()),
            action: "credential.set",
            provider_id: Some(provider_id),
            credential_id: Some(credential_id),
            // Field names help an operator; values are never recorded.
            details: Some(
                json!({ "label": label, "fields": secret.keys().collect::<Vec<_>>(),
                                  "organization_id": organization }),
            ),
            ..Audit::default()
        },
    )
    .await?;
    let resumed =
        super::onboarding::resume_after_login(&mut *tx, provider_id, organization).await?;
    // The organization now has its own login: its users' requests still waiting on a shared
    // shipment move to the organization's own (gap 6, without touching anyone else's).
    if let Some(organization) = organization {
        move_waiting_requests(&mut *tx, provider_id, organization).await?;
    }
    Ok((credential_id, resumed))
}

/// Stores what a requester typed with a tracking request (Phase 3): encrypted at once, but
/// held. No lookup, build or worker reads a held row; it is released only when a platform admin
/// approves or confirms the courier's site, and only where the organization has no login of
/// its own (`release_held`). It replaces the organization's earlier held secret for the
/// courier, never its login in use. A link given alone never wipes a login typed before it, and
/// a login typed alone keeps the link given before it: the two are merged. A secret holding
/// only the link is marked `link_only` and is never released (it is no login). Audited with the
/// field names only.
pub(crate) async fn hold_in(
    tx: &mut PgConnection,
    store: &impl SecretStore,
    provider_id: Uuid,
    organization: Option<Uuid>,
    user: Uuid,
    secret: &SecretFields,
) -> Result<Uuid, CredentialError> {
    validate_secret(secret)?;
    let earlier: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM provider_credentials
          WHERE provider_id = $1 AND revoked_at IS NULL AND held_at IS NOT NULL
            AND organization_id IS NOT DISTINCT FROM $2",
    )
    .bind(provider_id)
    .bind(organization)
    .fetch_optional(&mut *tx)
    .await?;
    let mut merged = secret.clone();
    let old = match earlier {
        Some(id) => match store.get_held(&mut *tx, id).await {
            // One that cannot be decrypted any more must not keep a new one out (DAF Phase 18).
            Err(CredentialError::Crypto(_)) => None,
            read => read?,
        },
        None => None,
    };
    if let Some(old) = old {
        let only_link = is_link_only(secret);
        for (name, value) in old {
            if only_link || name == "link_full" {
                merged.entry(name).or_insert(value);
            }
        }
    }
    let link_only = is_link_only(&merged);
    sqlx::query(
        "UPDATE provider_credentials SET revoked_at = now()
          WHERE provider_id = $1 AND revoked_at IS NULL AND held_at IS NOT NULL
            AND organization_id IS NOT DISTINCT FROM $2",
    )
    .bind(provider_id)
    .bind(organization)
    .execute(&mut *tx)
    .await?;
    let credential_id = Uuid::now_v7();
    store
        .put(
            &mut *tx,
            credential_id,
            provider_id,
            organization,
            "requester",
            &merged,
            true,
        )
        .await?;
    if link_only {
        sqlx::query("UPDATE provider_credentials SET link_only = true WHERE id = $1 AND held_at IS NOT NULL")
            .bind(credential_id)
            .execute(&mut *tx)
            .await?;
    }
    audit(
        &mut *tx,
        Audit {
            actor_type: "user",
            actor_id: Some(user.to_string()),
            action: "credential.held",
            provider_id: Some(provider_id),
            credential_id: Some(credential_id),
            details: Some(json!({ "fields": secret.keys().collect::<Vec<_>>(),
                                  "organization_id": organization })),
            ..Audit::default()
        },
    )
    .await?;
    Ok(credential_id)
}

/// Releases the held secrets of a courier whose site a platform admin has just approved or
/// confirmed, in the caller's transaction. A held secret is released only where its
/// organization has no login in use: one user's typed password never replaces the login the
/// organization's admin stored (the owner's decision; the admin stores a new one with PUT
/// login). Released, it is the organization's login; its users' waiting requests move to the
/// organization's own shipments. Returns how many were released.
pub(crate) async fn release_held(
    tx: &mut PgConnection,
    provider_id: Uuid,
) -> Result<u32, sqlx::Error> {
    release_held_of(tx, provider_id, None).await
}

/// Releases `organization`'s held secrets for a courier at once when its site is trusted
/// (`site_trusted!`), in the caller's transaction. Returns whether any was released.
pub(crate) async fn release_if_trusted(
    conn: &mut PgConnection,
    provider_id: Uuid,
    organization: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    let trusted: Option<Option<bool>> = sqlx::query_scalar(concat!(
        "SELECT ",
        site_trusted!("$2"),
        " FROM providers p WHERE p.id = $1"
    ))
    .bind(provider_id)
    .bind(organization)
    .fetch_optional(&mut *conn)
    .await?;
    if !trusted.flatten().unwrap_or(false) {
        return Ok(false);
    }
    Ok(release_held_of(conn, provider_id, Some(organization)).await? > 0)
}

/// The requesters' secrets of a courier whose chosen site changed to one not trusted yet go
/// back to being held (Phase 9): a login released for one candidate site must never reach
/// another the system has not confirmed. Only a courier without an adapter (being built):
/// nothing reads them meanwhile. Returns how many.
pub(crate) async fn hold_again(
    conn: &mut PgConnection,
    provider_id: Uuid,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE provider_credentials c SET held_at = now()
          WHERE c.provider_id = $1 AND c.origin = 'requester' AND c.held_at IS NULL
            AND c.revoked_at IS NULL
            AND NOT EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = $1)",
    )
    .bind(provider_id)
    .execute(conn)
    .await?
    .rows_affected())
}

/// Whether a requester's secret holds only the link they were given: no login.
pub(crate) fn is_link_only(secret: &SecretFields) -> bool {
    secret.len() == 1 && secret.contains_key("link_full")
}

/// `release_held`, for one owner only when `only` is set (`Some(None)`: the platform's).
/// A link-only secret is never released: the worker would get an empty login.
pub(crate) async fn release_held_of(
    tx: &mut PgConnection,
    provider_id: Uuid,
    only: Option<Option<Uuid>>,
) -> Result<u32, sqlx::Error> {
    let released: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "UPDATE provider_credentials h SET held_at = NULL
          WHERE h.provider_id = $1 AND h.revoked_at IS NULL AND h.held_at IS NOT NULL
            AND NOT h.link_only
            AND ($2 OR h.organization_id IS NOT DISTINCT FROM $3)
            AND NOT EXISTS (SELECT 1 FROM provider_credentials a
                             WHERE a.provider_id = h.provider_id AND a.revoked_at IS NULL
                               AND a.held_at IS NULL
                               AND a.organization_id IS NOT DISTINCT FROM h.organization_id)
         RETURNING h.id, h.organization_id",
    )
    .bind(provider_id)
    .bind(only.is_none())
    .bind(only.flatten())
    .fetch_all(&mut *tx)
    .await?;
    for (credential_id, organization) in &released {
        audit(
            &mut *tx,
            Audit {
                actor_type: "engine",
                action: "credential.released",
                provider_id: Some(provider_id),
                credential_id: Some(*credential_id),
                details: Some(json!({ "organization_id": organization })),
                ..Audit::default()
            },
        )
        .await?;
        super::onboarding::resume_after_login(&mut *tx, provider_id, *organization).await?;
        if let Some(organization) = organization {
            move_waiting_requests(&mut *tx, provider_id, *organization).await?;
        }
    }
    Ok(released.len() as u32)
}

/// Moves the waiting requests of `organization`'s users from a shared (`public`) shipment of
/// the courier to the organization's own (`org:<id>`), once the organization has a login: its
/// lookups are then made with it and shared only inside it. Only a lookup that has not started
/// moves (no events, the courier still being built, or failed waiting for a login). The shared
/// shipment's scope is never changed: other organizations' users stay on it, and never see the
/// organization's login's results (critique H3).
pub(crate) async fn move_waiting_requests(
    tx: &mut PgConnection,
    provider_id: Uuid,
    organization: Uuid,
) -> Result<u32, sqlx::Error> {
    let waiting: Vec<(Uuid, Uuid, String, Option<String>)> = sqlx::query_as(
        "SELECT r.id, r.user_id, s.tracking_number, s.number_type
           FROM tracking_requests r
           JOIN users u ON u.id = r.user_id
           JOIN shipments s ON s.id = r.shipment_id
           JOIN providers p ON p.id = s.provider_id
          WHERE p.id = $1 AND u.organization_id = $2 AND r.status = 'active'
            AND s.access_scope = 'public' AND s.archived_at IS NULL
            -- Nothing the courier showed, and no update this organization recorded by hand
            -- (it would stay behind on the shared shipment, Phase 7.2).
            AND NOT EXISTS (SELECT 1 FROM tracking_events e
                             WHERE e.shipment_id = s.id
                               AND (e.source = 'courier' OR e.organization_id = $2))
            AND (p.status = 'building' OR (p.status = 'failed' AND p.waiting_for_login)
                 -- A live courier that needs a login: requests kept without one (Phase 6).
                 OR (p.status = 'live' AND p.credential_mode = 'required'))
          ORDER BY r.id
          FOR UPDATE OF r",
    )
    .bind(provider_id)
    .bind(organization)
    .fetch_all(&mut *tx)
    .await?;
    let scope = format!("org:{organization}");
    let mut moved = 0;
    for (request_id, user_id, number, number_type) in waiting {
        let shipment = crate::db::tracking::upsert_active_shipment(
            &mut *tx,
            provider_id,
            &number,
            number_type.as_deref(),
            &scope,
        )
        .await?;
        let already =
            crate::db::tracking::find_active_request_id(&mut *tx, user_id, shipment.id).await?;
        if already.is_some() {
            // The user asks for it on the organization's shipment already: this one goes.
            sqlx::query(
                "UPDATE tracking_requests SET status = 'cancelled', cancelled_at = now(),
                                              updated_at = now()
                  WHERE id = $1",
            )
            .bind(request_id)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "UPDATE tracking_requests SET shipment_id = $2, updated_at = now() WHERE id = $1",
            )
            .bind(request_id)
            .bind(shipment.id)
            .execute(&mut *tx)
            .await?;
        }
        super::polling::defer_for_build(&mut *tx, shipment.id).await?;
        moved += 1;
    }
    Ok(moved)
}

/// Revokes the platform's credential in use for the provider. Returns whether there was one.
pub async fn revoke_credential(
    pool: &PgPool,
    provider_code: &str,
) -> Result<bool, CredentialError> {
    revoke_credential_for(pool, provider_code, None, Actor::admin_cli()).await
}

/// Revokes the login in use of one owner: an organization's own (`organization` set), or the
/// platform's. An organization could store its login but not take it back (bug fixes 4c1).
/// New tracking requests of the organization then use the platform's login, or none.
/// Shipments it tracked with its own login stay its own: for a courier that needs a login
/// they wait until the organization stores one again; where it is optional they go on
/// without one. Returns whether there was one.
pub async fn revoke_credential_for(
    pool: &PgPool,
    provider_code: &str,
    organization: Option<Uuid>,
    actor: Actor<'_>,
) -> Result<bool, CredentialError> {
    let mut tx = pool.begin().await?;
    let provider_id = sqlx::query_scalar::<_, Uuid>(
        // Locked as when a login is stored: the two happen one after the other.
        "SELECT id FROM providers WHERE code = $1 FOR UPDATE",
    )
    .bind(provider_code)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(CredentialError::UnknownProvider)?;
    let revoked = sqlx::query_scalar::<_, Uuid>(
        "UPDATE provider_credentials SET revoked_at = now()
         WHERE provider_id = $1 AND revoked_at IS NULL AND held_at IS NULL
           AND organization_id IS NOT DISTINCT FROM $2
         RETURNING id",
    )
    .bind(provider_id)
    .bind(organization)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(credential_id) = revoked {
        audit(
            &mut tx,
            Audit {
                actor_type: actor.kind,
                actor_id: actor.user_id.map(|id| id.to_string()),
                action: "credential.revoke",
                provider_id: Some(provider_id),
                credential_id: Some(credential_id),
                details: Some(json!({ "organization_id": organization })),
                ..Audit::default()
            },
        )
        .await?;
    }
    tx.commit().await?;
    Ok(revoked.is_some())
}

/// Marks the login a lookup used as refused, after the courier answered AUTH_INVALID: a wrong
/// or changed password is not a broken adapter, so nothing goes to the AI repair service, and
/// the login is not tried again (repeated failed sign-ins can lock the account). Lookups that
/// need it stop with `login_refused` until a new login is stored, which replaces this one.
///
/// The login is the one the Engine handed out for the attempt (the first, if several were): a
/// login stored meanwhile has not been tried yet and is left alone, even if its transaction
/// began before the dispatch (bug fixes 6c; it was found by time). One replaced or removed
/// since is not marked. Returns the credential marked, if any (a second AUTH_INVALID for the
/// same login marks nothing).
pub async fn mark_refused(
    conn: &mut PgConnection,
    job_id: Uuid,
    attempt: i32,
    reason: &str,
) -> Result<Option<Uuid>, sqlx::Error> {
    let reason: String = reason.chars().take(500).collect();
    let marked: Option<(Uuid, Uuid)> = sqlx::query_as(
        "UPDATE provider_credentials c SET refused_at = now(), refused_reason = $3
           FROM tracking_jobs j
           JOIN shipments s ON s.id = j.shipment_id
           JOIN job_attempts a ON a.job_id = j.id AND a.attempt = $2
          WHERE j.id = $1 AND c.id = a.credential_id AND c.provider_id = s.provider_id
            AND c.revoked_at IS NULL AND c.refused_at IS NULL AND c.held_at IS NULL
         RETURNING c.id, c.provider_id",
    )
    .bind(job_id)
    .bind(attempt)
    .bind(&reason)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((credential_id, provider_id)) = marked else {
        return Ok(None);
    };
    tracing::warn!(%credential_id, %job_id, "the courier refused the stored login; it waits for a new one");
    let closed = close_lookups_with(conn, credential_id).await?;
    audit(
        conn,
        Audit {
            actor_type: "engine",
            action: "credential.refused",
            allowed: true,
            provider_id: Some(provider_id),
            credential_id: Some(credential_id),
            details: Some(
                json!({ "job_id": job_id, "attempt": attempt, "lookups_closed": closed }),
            ),
            ..Audit::default()
        },
    )
    .await?;
    login_notice(conn, credential_id, "login.refused").await?;
    Ok(Some(credential_id))
}

/// Tells about a refused or expiring login (Phase 9, A22): one alert for the platform's
/// admins (`login_refused` / `login_expiring`: the courier's code and ids, never a value), and
/// a webhook notice to the login's organization (the platform's webhook for the platform's
/// login). Nobody else is told. Once per login.
async fn login_notice(
    conn: &mut PgConnection,
    credential_id: Uuid,
    event: &str,
) -> Result<(), sqlx::Error> {
    let kind = if event == "login.refused" {
        "login_refused"
    } else {
        "login_expiring"
    };
    sqlx::query(
        "SELECT raise_alert($2, p.code,
                            jsonb_build_object('code', p.code, 'credential_id', c.id,
                                               'organization_id', c.organization_id,
                                               'expires_at', c.expires_at),
                            c.id::text)
           FROM provider_credentials c JOIN providers p ON p.id = c.provider_id
          WHERE c.id = $1 AND c.held_at IS NULL",
    )
    .bind(credential_id)
    .bind(kind)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO webhook_deliveries (id, event, provider_id, notice_key, organization_id)
         SELECT gen_random_uuid(), $2, c.provider_id, $2 || ':' || c.id::text, c.organization_id
           FROM provider_credentials c
          WHERE c.id = $1 AND c.held_at IS NULL
            AND (c.organization_id IS NULL
                 OR EXISTS (SELECT 1 FROM organization_webhooks w
                             WHERE w.organization_id = c.organization_id))
         ON CONFLICT DO NOTHING",
    )
    .bind(credential_id)
    .bind(event)
    .execute(conn)
    .await?;
    Ok(())
}

/// The longest a login's expiry may be set ahead (A22).
pub const MAX_EXPIRY_YEARS: i64 = 5;

/// Checks an expiry given with a login: in the future, at most `MAX_EXPIRY_YEARS` ahead.
pub fn check_expiry(at: Timestamp) -> Result<(), &'static str> {
    let now = Timestamp::now();
    if at <= now {
        Err("must be in the future")
    } else if at > now + time::Duration::days(366 * MAX_EXPIRY_YEARS) {
        Err("must be at most 5 years ahead")
    } else {
        Ok(())
    }
}

/// Records when a stored login expires (A22). The expiry itself changes nothing: the courier
/// decides when it stops taking the login; the organization is only warned 7 days before.
pub async fn set_expiry(
    pool: &PgPool,
    credential_id: Uuid,
    expires_at: Option<Timestamp>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE provider_credentials SET expires_at = $2, expiry_warned_at = NULL
          WHERE id = $1 AND held_at IS NULL",
    )
    .bind(credential_id)
    .bind(expires_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// Maintenance (A22): a login in use that expires within 7 days is warned about once. Returns
/// how many were.
pub async fn warn_expiring(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let due: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE provider_credentials SET expiry_warned_at = now()
          WHERE revoked_at IS NULL AND held_at IS NULL AND expiry_warned_at IS NULL
            AND expires_at > now() AND expires_at <= now() + interval '7 days'
          RETURNING id",
    )
    .fetch_all(&mut *tx)
    .await?;
    for credential_id in &due {
        login_notice(&mut tx, *credential_id, "login.expiring").await?;
    }
    tx.commit().await?;
    Ok(due.len() as u64)
}

/// Closes the lookups in flight that would sign in with this login, which the courier has
/// just refused: queued ones were still handed it, and each sign-in with it could count
/// towards locking the account (bug fixes 4c1). Each is closed as a retryable failure, so the
/// retry scheduler decides as for any retry: a courier that needs a login ends the lookup
/// with "refused login"; one where it is optional looks up again without it. An attempt a
/// worker has already finished is closed by its result first and is left alone. A job another
/// transaction holds (its own result, a second refusal) is skipped rather than waited for: two
/// refusals at once would otherwise wait on each other; a skipped lookup is still refused the
/// login by `resolve`. Returns how many were closed.
async fn close_lookups_with(
    conn: &mut PgConnection,
    credential_id: Uuid,
) -> Result<u64, sqlx::Error> {
    let in_flight: Vec<(Uuid, i32)> = sqlx::query_as(
        "SELECT j.id, j.attempt
           FROM provider_credentials c
           JOIN shipments s ON s.provider_id = c.provider_id
           JOIN tracking_jobs j ON j.shipment_id = s.id
          WHERE c.id = $1 AND c.held_at IS NULL AND j.status IN ('QUEUED', 'PROCESSING')
            -- Not a job whose result the operator holds (DAF Phase 5).
            AND NOT EXISTS (SELECT 1 FROM daf_holds h WHERE h.job_id = j.id AND h.state = 'held')
            AND s.access_scope = COALESCE('org:' || c.organization_id::text, 'public')
            -- Never a run of a general task (DAF Phase 13): one that cannot be taken back may be
            -- half done, and another try would do it twice. One still queued is refused the
            -- login by `resolve`.
            AND s.inputs IS NULL
          ORDER BY j.id
          FOR UPDATE OF j SKIP LOCKED",
    )
    .bind(credential_id)
    .fetch_all(&mut *conn)
    .await?;
    let closure = super::close_attempt::Closure::Failed {
        class: crate::domain::ErrorClass::AuthInvalid,
        message: "the courier refused the stored login; a new one must be stored",
        retryable: true,
        retry_after_ms: None,
        closed_by: super::close_attempt::ClosedBy::Engine,
        execution_id: None,
    };
    let mut closed = 0;
    for (job_id, attempt) in in_flight {
        // The try is not the lookup's fault and is given back: a lookup on its last try would
        // otherwise end, although one where the login is optional may go on without it.
        // Bounded: a refused login stays refused, so each lookup gets at most one per login.
        sqlx::query("UPDATE tracking_jobs SET max_attempts = max_attempts + 1 WHERE id = $1")
            .bind(job_id)
            .execute(&mut *conn)
            .await?;
        let policy = super::close_attempt::RetryPolicy::default();
        if super::close_attempt::close_attempt(conn, job_id, attempt, &closure, policy)
            .await?
            .is_some()
        {
            closed += 1;
        } else {
            sqlx::query("UPDATE tracking_jobs SET max_attempts = max_attempts - 1 WHERE id = $1")
                .bind(job_id)
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(closed)
}

/// The login the AI repair service may use while it builds or repairs an adapter: only for a
/// task that is running under the claim `claim_token`, and audited each time. The service fills
/// it into the agent's requests and never shows it to the model (Phase 12).
///
/// Only a login that already belongs to the work is used (bug fixes 2, item 10): the platform's
/// own login; for a new courier, the login of the organization that added it; for a repair,
/// the login of an organization whose lookups failed with the broken adapter (the failure
/// samples of the last `repairs::WINDOW_HOURS` before the task). Another organization's login
/// is never used for work it did not ask for. Only a login of the owner chosen when the task
/// was claimed (`repair_tasks.login_scope`) is given: the claim's samples and trial numbers
/// are that owner's and shared shipments (bug fixes 6a). `Ok(None)`: no such running claim,
/// or no such login stored.
pub async fn login_for_repair(
    pool: &PgPool,
    store: &impl SecretStore,
    task_id: Uuid,
    claim_token: Uuid,
) -> Result<Option<SecretFields>, CredentialError> {
    let mut conn = pool.acquire().await?;
    let found: Option<(Uuid, Uuid)> = sqlx::query_as(concat!(
        "SELECT p.id, c.id",
        repair_logins!(),
        " AND t.status = 'running' AND t.claim_token = $3
          -- A search for a courier's site logs in nowhere (Phase 1).
          AND t.kind <> 'discover'
          -- A task claimed before bug fixes 6a has no login_scope; it keeps the old choice.
          AND (t.login_scope IS NULL OR t.login_scope = ",
        login_scope!(),
        ")
          ORDER BY (c.organization_id IS NULL) DESC, c.created_at DESC
          LIMIT 1"
    ))
    .bind(task_id)
    .bind(super::repairs::WINDOW_HOURS)
    .bind(claim_token)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((provider_id, credential_id)) = found else {
        return Ok(None);
    };
    let secret = store
        .get(&mut conn, credential_id)
        .await?
        .map(without_link)
        .filter(|s| !s.is_empty());
    audit(
        &mut conn,
        Audit {
            actor_type: "ai_repair",
            action: "credential.agent_use",
            allowed: secret.is_some(),
            provider_id: Some(provider_id),
            credential_id: Some(credential_id),
            details: Some(json!({ "repair_task_id": task_id })),
            ..Audit::default()
        },
    )
    .await?;
    Ok(secret)
}

/// The whole link behind a running task (Phase 6): the admin's tracking address with its
/// hidden query (`tracking_url` + `tracking_url_rest`), or else the link a requester gave,
/// stored with the login the build may use (`link_full`). Only for a task running under
/// `claim_token`, never for a site search; audited each time (`link.agent_use`). The service
/// fills it into the agent's requests as `{{link.full}}` and never shows it to the model.
pub async fn link_for_repair(
    pool: &PgPool,
    store: &impl SecretStore,
    task_id: Uuid,
    claim_token: Uuid,
) -> Result<Option<String>, CredentialError> {
    let mut conn = pool.acquire().await?;
    let provider: Option<(Uuid, Option<String>)> = sqlx::query_as(
        "SELECT p.id, p.tracking_url FROM repair_tasks t
           JOIN providers p ON p.id = COALESCE(
                (SELECT a.provider_id FROM adapters a WHERE a.key = t.adapter_key),
                (SELECT q.id FROM providers q WHERE q.code = t.adapter_key))
          WHERE t.id = $1 AND t.status = 'running' AND t.claim_token = $2
            AND t.kind <> 'discover'",
    )
    .bind(task_id)
    .bind(claim_token)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((provider_id, tracking_url)) = provider else {
        return Ok(None);
    };
    let mut link = match (
        tracking_url,
        open_for_provider(&mut conn, store, provider_id).await?,
    ) {
        (Some(url), Some(rest)) => Some(format!("{url}{rest}")),
        _ => None,
    };
    let mut credential_id = None;
    if link.is_none() {
        // A link given alone is held for good (it is no login), but the build may read it.
        let found: Option<(Uuid, bool)> = sqlx::query_as(concat!(
            "SELECT c.id, c.held_at IS NOT NULL",
            repair_logins!(link),
            " AND t.status = 'running' AND t.claim_token = $3 AND c.origin = 'requester'
              -- A held link only where a release would send it (Phase 9: a trusted site).
              AND (c.held_at IS NULL OR ",
            site_trusted!("c.organization_id"),
            ")
              AND (t.login_scope IS NULL OR t.login_scope = ",
            login_scope!(),
            // A link given alone is no login: a build running without one may read it.
            " OR (c.link_only AND t.login_scope = 'none'))
              ORDER BY (c.organization_id IS NULL) DESC, c.created_at DESC LIMIT 1"
        ))
        .bind(task_id)
        .bind(super::repairs::WINDOW_HOURS)
        .bind(claim_token)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some((id, held)) = found {
            credential_id = Some(id);
            let secret = if held {
                store.get_held(&mut conn, id).await?
            } else {
                store.get(&mut conn, id).await?
            };
            link = secret.and_then(|secret| secret.get("link_full")?.as_str().map(str::to_owned));
        }
    }
    audit(
        &mut conn,
        Audit {
            actor_type: "ai_repair",
            action: "link.agent_use",
            allowed: link.is_some(),
            provider_id: Some(provider_id),
            credential_id,
            details: Some(json!({ "repair_task_id": task_id })),
            ..Audit::default()
        },
    )
    .await?;
    Ok(link)
}

/// What an operator may see of a credential: everything except the secret.
#[derive(Debug, sqlx::FromRow)]
pub struct CredentialSummary {
    pub id: Uuid,
    pub provider_code: String,
    pub label: String,
    pub key_version: i32,
    pub created_at: Timestamp,
    pub revoked_at: Option<Timestamp>,
    /// The courier refused this login (wrong or changed password).
    pub refused_at: Option<Timestamp>,
    /// A requester's secret, waiting for the courier's site to be approved (Phase 3).
    pub held: bool,
    /// It cannot be decrypted with the master key the Engine has (DAF Phase 18).
    pub unreadable: bool,
}

/// What a person who may store logins sees of them (DAF Phase 18): never a value.
#[derive(Debug, sqlx::FromRow)]
pub struct Login {
    pub code: String,
    pub name: String,
    pub kind: String,
    pub label: String,
    /// The organization whose own login it is; none: the platform's.
    pub organization: Option<String>,
    /// held, unreadable, refused, expired or in_use.
    pub state: String,
    pub stored_at: Timestamp,
    /// The e-mail address of who stored it; none for the command line.
    pub stored_by: Option<String>,
    /// When it was last handed to a worker or to a build.
    pub last_used_at: Option<Timestamp>,
    pub expires_at: Option<Timestamp>,
}

/// The logins stored now: of one organization, or (`None`, a platform admin) all of them. A
/// link a requester gave alone is no login and is left out.
pub async fn logins(pool: &PgPool, organization: Option<Uuid>) -> Result<Vec<Login>, sqlx::Error> {
    sqlx::query_as::<_, Login>(
        "SELECT p.code, p.name, p.kind, c.label, o.name AS organization,
                CASE WHEN c.held_at IS NOT NULL THEN 'held'
                     WHEN c.unreadable_at IS NOT NULL THEN 'unreadable'
                     WHEN c.refused_at IS NOT NULL THEN 'refused'
                     WHEN c.expires_at <= now() THEN 'expired'
                     ELSE 'in_use' END AS state,
                c.created_at AS stored_at,
                (SELECT u.email FROM audit_log l JOIN users u ON u.id::text = l.actor_id
                  WHERE l.credential_id = c.id AND l.action IN ('credential.set', 'credential.held')
                  ORDER BY l.occurred_at LIMIT 1) AS stored_by,
                (SELECT max(l.occurred_at) FROM audit_log l
                  WHERE l.credential_id = c.id AND l.outcome = 'allowed'
                    AND l.action IN ('credential.resolve', 'credential.agent_use')) AS last_used_at,
                c.expires_at
           FROM provider_credentials c
           JOIN providers p ON p.id = c.provider_id
           LEFT JOIN organizations o ON o.id = c.organization_id
          WHERE c.revoked_at IS NULL AND NOT c.link_only
            AND ($1::uuid IS NULL OR c.organization_id = $1)
          ORDER BY p.name, p.code, o.name NULLS FIRST, state LIMIT 1000",
    )
    .bind(organization)
    .fetch_all(pool)
    .await
}

/// A general task's run signed in with the stored login and its site asked for the sign-in
/// again (DAF Phase 18): the login is marked refused, so that it is not tried a second time,
/// and the run goes on by asking its user. Only for the job's own worker, on the attempt in
/// flight that was handed the login. Returns whether a login was marked.
pub async fn refused_by_site(
    pool: &PgPool,
    worker: &WorkerIdentity,
    job_id: Uuid,
    attempt: i32,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let own: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
                         WHERE j.id = $1 AND j.attempt = $2 AND j.adapter_id = $3
                           AND j.status IN ('QUEUED', 'PROCESSING') AND s.inputs IS NOT NULL)",
    )
    .bind(job_id)
    .bind(attempt)
    .bind(worker.adapter_id)
    .fetch_one(&mut *tx)
    .await?;
    if !own {
        return Ok(false);
    }
    let marked = mark_refused(
        &mut tx,
        job_id,
        attempt,
        "the site asked for the sign-in again after this login was given",
    )
    .await?;
    tx.commit().await?;
    Ok(marked.is_some())
}

pub async fn list_credentials(pool: &PgPool) -> Result<Vec<CredentialSummary>, sqlx::Error> {
    sqlx::query_as::<_, CredentialSummary>(
        "SELECT c.id, p.code AS provider_code, c.label, c.key_version, c.created_at, c.revoked_at,
                c.refused_at, c.held_at IS NOT NULL AS held, c.unreadable_at IS NOT NULL AS unreadable
         FROM provider_credentials c JOIN providers p ON p.id = c.provider_id
         ORDER BY p.code, c.created_at DESC",
    )
    .fetch_all(pool)
    .await
}

/// A worker's request to exchange a credential reference for the secret.
#[derive(Debug, Clone, Copy)]
pub struct ResolveRequest {
    pub credential_ref: Uuid,
    pub job_id: Uuid,
    pub attempt: i32,
}

#[derive(Debug)]
pub enum Resolved {
    /// The secret and the id of the credential it is: the one in use now, which is not the
    /// reference asked for if the login was replaced since. A worker hiding a login on a
    /// resumed lookup tells from it that its session signed in with another one (bug fixes 6b).
    Secret(SecretFields, Uuid),
    /// The reason is for the audit log and the Engine's own log, not for the caller.
    Denied(&'static str),
}

#[derive(sqlx::FromRow)]
struct JobForResolve {
    status: String,
    attempt: i32,
    adapter_id: Uuid,
    provider_id: Uuid,
    access_scope: String,
}

/// Decides whether `worker` may have the secret for this job, and returns it if so.
///
/// Allowed only when all of these hold:
///   1. the job exists and belongs to the adapter the worker's token is bound to;
///   2. the named attempt is the job's current attempt and is in flight (QUEUED or PROCESSING);
///   3. the reference names a credential of the job's provider;
///   4. that provider has a credential in use (if it was replaced since dispatch, the
///      current one is returned) that the courier has not refused.
///
/// Every call writes one audit-log row.
pub async fn resolve(
    pool: &PgPool,
    store: &impl SecretStore,
    worker: &WorkerIdentity,
    request: ResolveRequest,
) -> Result<Resolved, CredentialError> {
    let mut conn = pool.acquire().await?;
    let job = sqlx::query_as::<_, JobForResolve>(
        "SELECT j.status::text AS status, j.attempt, j.adapter_id, s.provider_id, s.access_scope
         FROM tracking_jobs j JOIN shipments s ON s.id = j.shipment_id
         WHERE j.id = $1",
    )
    .bind(request.job_id)
    .fetch_optional(&mut *conn)
    .await?;

    let mut provider_id = None;
    let mut credential_id = None;
    let decision: Result<(SecretFields, Uuid), &'static str> = 'decide: {
        let Some(job) = job else {
            break 'decide Err("unknown_job");
        };
        if job.adapter_id != worker.adapter_id {
            break 'decide Err("job_belongs_to_another_adapter");
        }
        provider_id = Some(job.provider_id);
        if job.attempt != request.attempt || !matches!(job.status.as_str(), "QUEUED" | "PROCESSING")
        {
            break 'decide Err("attempt_not_in_flight");
        }
        let reference_is_valid = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM provider_credentials
                             WHERE id = $1 AND provider_id = $2 AND held_at IS NULL)",
        )
        .bind(request.credential_ref)
        .bind(job.provider_id)
        .fetch_one(&mut *conn)
        .await?;
        if !reference_is_valid {
            break 'decide Err("reference_not_for_this_provider");
        }
        // The login of the shipment's organization for its own lookups, the platform's otherwise.
        let active = sqlx::query_as::<_, (Uuid, bool)>(
            "SELECT id, refused_at IS NOT NULL FROM provider_credentials
              WHERE provider_id = $1 AND revoked_at IS NULL AND held_at IS NULL
                AND organization_id IS NOT DISTINCT FROM $2",
        )
        .bind(job.provider_id)
        .bind(crate::db::providers::scope_organization(&job.access_scope))
        .fetch_optional(&mut *conn)
        .await?;
        let Some((active, refused)) = active else {
            break 'decide Err("no_credential_in_use");
        };
        credential_id = Some(active);
        if refused {
            // A lookup queued before the courier refused this login would sign in with it
            // again: each failed sign-in can count towards locking the account (bug fixes 4c1).
            break 'decide Err("credential_refused");
        }
        match store.get(&mut conn, active).await {
            Ok(Some(secret)) => {
                let secret = without_link(secret);
                // The first login handed out for the attempt is the one its adapter signed in
                // with: a refusal is that one's (bug fixes 6c, `mark_refused`).
                sqlx::query(
                    "UPDATE job_attempts SET credential_id = $3
                      WHERE job_id = $1 AND attempt = $2 AND credential_id IS NULL",
                )
                .bind(request.job_id)
                .bind(request.attempt)
                .bind(active)
                .execute(&mut *conn)
                .await?;
                Ok((secret, active))
            }
            Ok(None) => Err("no_credential_in_use"),
            Err(CredentialError::Crypto(error)) => {
                tracing::error!(%error, credential_id = %active, "stored credential cannot be decrypted");
                // The next one is told before it starts (DAF Phase 18).
                sqlx::query(
                    "UPDATE provider_credentials SET unreadable_at = now()
                      WHERE id = $1 AND revoked_at IS NULL AND held_at IS NULL",
                )
                .bind(active)
                .execute(&mut *conn)
                .await?;
                Err("decryption_failed")
            }
            Err(other) => return Err(other),
        }
    };

    audit(
        &mut conn,
        Audit {
            actor_type: "worker",
            actor_id: Some(worker.token_id.to_string()),
            action: "credential.resolve",
            allowed: decision.is_ok(),
            reason: decision.as_ref().err().copied(),
            provider_id,
            credential_id,
            job_id: Some(request.job_id),
            attempt: Some(request.attempt),
            details: Some(json!({ "adapter_key": worker.adapter_key })),
        },
    )
    .await?;

    Ok(match decision {
        Ok((secret, credential_id)) => Resolved::Secret(secret, credential_id),
        Err(reason) => {
            tracing::warn!(reason, job_id = %request.job_id, adapter = %worker.adapter_key, "credential resolve denied");
            Resolved::Denied(reason)
        }
    })
}
