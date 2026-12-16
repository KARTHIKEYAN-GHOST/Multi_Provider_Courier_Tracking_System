//! Webhooks: "a challenge waits" sent to an organization's own webhook, or to the platform's
//! (Review_1 part 2); and notices about a courier (Phase 7.6): `courier.live`,
//! `courier.failed` and `courier.no_online_tracking`, sent to each organization whose users
//! wait on it and to the platform's webhook (made by a database trigger on the courier's
//! status, migration 0060). Since Phase 9: `shipment.status_changed` to each organization with
//! an active request on a shipment whose status changed (A10, migration 0063), and
//! `login.refused` / `login.expiring` to a login's organization (A22).
//!
//! A message carries identifiers only (challenge, kind, courier code, expiry, a link to answer
//! it; for a notice a fixed reason word, the organization's own request ids and when the
//! courier is tried again), never the prompt, the picture, a tracking number, a courier's
//! name or a failure's text (it can hold a page's text): it leaves the system. It is signed
//! with HMAC-SHA256 over `<timestamp>.<body>`, so the receiver can tell it came from here and
//! is fresh.
//!
//! The Engine posts to addresses other people chose, so every send is fenced: https only; the
//! name is resolved first and every address it resolves to must be public (no loopback,
//! private, link-local, shared, unique-local, multicast or documentation range, also not
//! embedded in an IPv6 address); the connection goes to the checked address only (no second
//! lookup that could answer differently); no redirects; ten seconds at most; the answer is not
//! read.

use std::{
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use hmac::{KeyInit, Mac};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::credentials::PgSecretStore;
use super::crypto::{MasterKey, Sealed};
use crate::timestamp::Timestamp;

/// Tries per delivery; then it is given up (`failed`).
pub const MAX_TRIES: i32 = 6;
pub const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const BATCH: i64 = 20;
/// How long a claimed delivery is held while its batch is sent (side by side, each at most
/// 5 s to resolve and 10 s to send).
const CLAIM_S: i64 = 60;
/// Settled deliveries are kept this long, then deleted.
const KEEP_DAYS: i64 = 7;

pub(crate) fn binding(organization: Uuid) -> Vec<u8> {
    format!("webhook:{organization}").into_bytes()
}

// ----------------------------------------------------------------------------- the address

/// The webhook address, checked: `https://`, a host name (no address literal, no user or
/// password, not a local name), at most 500 characters. The address is resolved and checked
/// again at every send (`resolve_public`).
pub fn check_url(url: &str) -> Result<reqwest::Url, &'static str> {
    if url.len() > 500 || url.chars().any(char::is_control) {
        return Err("the address must be at most 500 characters, without control characters");
    }
    let parsed = reqwest::Url::parse(url).map_err(|_| "the address is not a valid URL")?;
    if parsed.scheme() != "https" {
        return Err("the address must start with https://");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("the address must not carry a user name or password");
    }
    // The parser has already turned every spelling of an address (0x7f000001, 2130706433,
    // [::1]) into its plain form.
    let Some(host) = parsed.host_str() else {
        return Err("the address has no host");
    };
    if host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok()
    {
        return Err("the address must use a host name, not an IP address");
    }
    let host = host.to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    let local = !host.contains('.')
        || host == "localhost"
        || [
            ".localhost",
            ".local",
            ".internal",
            ".lan",
            ".home.arpa",
            ".invalid",
            ".test",
        ]
        .iter()
        .any(|suffix| host.ends_with(suffix));
    if local {
        return Err("the address must be a public name");
    }
    if parsed.fragment().is_some() {
        return Err("the address must not have a #fragment");
    }
    // The https ports only: a name pointing at a machine's public address must not reach its
    // other services (ssh, a database) through the Engine.
    if !matches!(parsed.port(), None | Some(443) | Some(8443)) {
        return Err("the address must use port 443 or 8443");
    }
    Ok(parsed)
}

/// Whether an address is on the public internet: not this machine, a private network, a
/// shared or reserved range, nor one of those embedded in an IPv6 address.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => public_v6(v6),
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0                                    // "this network"
        || a == 10                              // private
        || a == 127                             // loopback
        || (a == 100 && (64..=127).contains(&b)) // shared (carrier-grade NAT)
        || (a == 169 && b == 254)               // link-local
        || (a == 172 && (16..=31).contains(&b)) // private
        || (a == 192 && b == 0 && c == 0)       // IETF protocol assignments
        || (a == 192 && b == 0 && c == 2)       // documentation
        || (a == 192 && b == 88 && c == 99)     // 6to4 relay
        || (a == 192 && b == 31 && c == 196)    // AS112
        || (a == 192 && b == 52 && c == 193)    // AMT
        || (a == 192 && b == 175 && c == 48)    // AS112 (direct delegation)
        || (a == 192 && b == 168)               // private
        || (a == 198 && (18..=19).contains(&b)) // benchmarking
        || (a == 198 && b == 51 && c == 100)    // documentation
        || (a == 203 && b == 0 && c == 113)     // documentation
        || a >= 224) // multicast, reserved, broadcast
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let embedded_v4 = |high: u16, low: u16| {
        Ipv4Addr::new((high >> 8) as u8, high as u8, (low >> 8) as u8, low as u8)
    };
    // IPv4-mapped (::ffff:a.b.c.d) and IPv4-compatible (::a.b.c.d): the IPv4 address decides.
    if s[..5] == [0, 0, 0, 0, 0] && (s[5] == 0xffff || s[5] == 0) {
        return s[5] == 0xffff && public_v4(embedded_v4(s[6], s[7]));
    }
    // NAT64 (64:ff9b::/96): the IPv4 address decides. The local-use NAT64 range is refused.
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return public_v4(embedded_v4(s[6], s[7]));
    }
    if s[0] == 0x64 && s[1] == 0xff9b {
        return false;
    }
    // 6to4 (2002::/16) carries an IPv4 address in its next 32 bits.
    if s[0] == 0x2002 {
        return public_v4(embedded_v4(s[1], s[2]));
    }
    // Only global unicast (2000::/3), less Teredo (2001::/32), ORCHID and documentation.
    (s[0] & 0xe000) == 0x2000
        && !(s[0] == 0x2001 && s[1] == 0)
        && !(s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0) // benchmarking 2001:2::/48
        && !(s[0] == 0x2001 && (0x0010..=0x002f).contains(&s[1]))
        && !(s[0] == 0x2001 && s[1] == 0x0db8)
        && !(s[0] == 0x3fff && s[1] < 0x1000)
}

/// Resolves the webhook's host and returns one address to connect to, if every address it
/// resolves to is public. One non-public address refuses the whole name: a name pointing
/// inside as well as outside is not a webhook.
pub async fn resolve_public(url: &reqwest::Url) -> Result<SocketAddr, &'static str> {
    let host = url.host_str().ok_or("the address has no host")?;
    let port = url.port_or_known_default().unwrap_or(443);
    let addresses: Vec<SocketAddr> = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((host, port)),
    )
    .await
    .map_err(|_| "the name did not resolve in time")?
    .map_err(|_| "the name does not resolve")?
    .collect();
    if addresses.is_empty() {
        return Err("the name does not resolve");
    }
    if addresses.iter().any(|a| !is_public(a.ip())) {
        return Err("the name resolves to an address that is not public");
    }
    Ok(addresses[0])
}

// ----------------------------------------------------------------------------- signing

/// `sha256=<hex>` of HMAC-SHA256(secret, "<timestamp>.<body>").
pub fn signature(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
    let mut mac = <hmac::Hmac<sha2::Sha256> as KeyInit>::new_from_slice(secret)
        .expect("HMAC takes a key of any length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

// ----------------------------------------------------------------------------- an organization's webhook

#[derive(Debug)]
pub struct Webhook {
    pub url: String,
    pub created_at: Timestamp,
}

/// Sets the organization's webhook, with a new secret (64 hexadecimal characters), returned
/// here only: it is stored encrypted and never shown again.
pub async fn set(
    pool: &PgPool,
    master: &MasterKey,
    organization: Uuid,
    user: Uuid,
    url: &str,
) -> Result<(Webhook, String), sqlx::Error> {
    let secret = hex::encode(super::crypto::os_random::<32>());
    let sealed = master.seal(secret.as_bytes(), &binding(organization));
    let created_at: Timestamp = sqlx::query_scalar(
        "INSERT INTO organization_webhooks
             (organization_id, url, wrapped_key, key_nonce, ciphertext, nonce, key_version, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (organization_id) DO UPDATE SET
             url = EXCLUDED.url, wrapped_key = EXCLUDED.wrapped_key, key_nonce = EXCLUDED.key_nonce,
             ciphertext = EXCLUDED.ciphertext, nonce = EXCLUDED.nonce,
             key_version = EXCLUDED.key_version, created_by = EXCLUDED.created_by,
             created_at = now()
         RETURNING created_at",
    )
    .bind(organization)
    .bind(url)
    .bind(&sealed.wrapped_key)
    .bind(sealed.key_nonce.as_slice())
    .bind(&sealed.ciphertext)
    .bind(sealed.nonce.as_slice())
    .bind(sealed.key_version)
    .bind(user)
    .fetch_one(pool)
    .await?;
    Ok((
        Webhook {
            url: url.to_owned(),
            created_at,
        },
        secret,
    ))
}

pub async fn get(pool: &PgPool, organization: Uuid) -> Result<Option<Webhook>, sqlx::Error> {
    let row: Option<(String, Timestamp)> = sqlx::query_as(
        "SELECT url, created_at FROM organization_webhooks WHERE organization_id = $1",
    )
    .bind(organization)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(url, created_at)| Webhook { url, created_at }))
}

/// Where the organization's calls go and what they are signed with; none when it has no webhook
/// or its secret cannot be read.
pub(crate) async fn address_and_secret(
    conn: &mut sqlx::PgConnection,
    master: &MasterKey,
    organization: Uuid,
) -> Result<Option<(reqwest::Url, Vec<u8>)>, sqlx::Error> {
    type Row = (String, i32, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>);
    let row: Option<Row> = sqlx::query_as(
        "SELECT url, key_version, wrapped_key, key_nonce, ciphertext, nonce
           FROM organization_webhooks WHERE organization_id = $1",
    )
    .bind(organization)
    .fetch_optional(conn)
    .await?;
    Ok(row.and_then(
        |(url, key_version, wrapped_key, key_nonce, ciphertext, nonce)| {
            let sealed = Sealed {
                key_version,
                wrapped_key,
                key_nonce: key_nonce.try_into().ok()?,
                ciphertext,
                nonce: nonce.try_into().ok()?,
            };
            let secret = master.open(&sealed, &binding(organization)).ok()?;
            Some((check_url(&url).ok()?, secret))
        },
    ))
}

/// Removes the organization's webhook. Its address, when there was one (for the audit: the
/// host is recorded like at `webhook.set`).
pub async fn delete(pool: &PgPool, organization: Uuid) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("DELETE FROM organization_webhooks WHERE organization_id = $1 RETURNING url")
        .bind(organization)
        .fetch_optional(pool)
        .await
}

// ----------------------------------------------------------------------------- sending

/// The platform's webhook (`ENGINE_WEBHOOK_URL`, `ENGINE_WEBHOOK_SECRET`).
#[derive(Clone)]
pub struct PlatformWebhook {
    pub url: reqwest::Url,
    pub secret: String,
}

#[derive(Clone)]
pub struct DeliverySettings {
    pub platform: Option<PlatformWebhook>,
    /// The Engine's public address: `{url}/v1/interventions/{id}` is the link in the message.
    pub public_url: Option<String>,
}

/// One webhook call, ready to go.
pub struct Outgoing {
    pub url: reqwest::Url,
    pub body: Vec<u8>,
    pub delivery_id: Uuid,
    pub timestamp: i64,
    pub signature: String,
}

/// Sends a call; `Ok(status)` when the receiver answered. Real sends go through [`HttpSender`];
/// the tests use their own.
pub trait Sender: Send + Sync {
    fn send(&self, call: &Outgoing) -> impl Future<Output = Result<u16, String>> + Send;
}

/// Sends over https to the resolved, checked address only.
pub struct HttpSender {
    tls: Arc<rustls::ClientConfig>,
}

/// TLS 1.2 and 1.3 against the public certificate authorities; also for the mail server (DAF
/// Phase 15).
pub(crate) fn tls_config() -> Arc<rustls::ClientConfig> {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // ring, not aws-lc: no C toolchain or heavy build for the Engine. rustls marks it
    // deprecated only for lacking post-quantum key exchange, which a signed notice with
    // identifiers only does not need.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("the ring provider supports the default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(tls)
}

impl Default for HttpSender {
    fn default() -> Self {
        HttpSender { tls: tls_config() }
    }
}

/// Why a call has no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    /// It never left: the receiver cannot have it.
    NotSent(String),
    /// It left, or may have: the receiver may have it.
    Unknown(String),
}

impl Sender for HttpSender {
    async fn send(&self, call: &Outgoing) -> Result<u16, String> {
        self.post(call, SEND_TIMEOUT)
            .await
            .map_err(|(SendError::NotSent(why) | SendError::Unknown(why))| why)
    }
}

impl HttpSender {
    /// Sends a call within `timeout`, and says of one without an answer whether it left.
    pub async fn post(&self, call: &Outgoing, timeout: Duration) -> Result<u16, SendError> {
        let address = resolve_public(&call.url)
            .await
            .map_err(|why| SendError::NotSent(why.to_owned()))?;
        let host = call.url.host_str().unwrap_or_default().to_owned();
        let client = reqwest::Client::builder()
            .use_preconfigured_tls((*self.tls).clone())
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(timeout)
            .no_proxy()
            // The checked address, and no other lookup.
            .resolve(&host, address)
            .user_agent("courier-tracking-engine-webhook/1")
            .build()
            .map_err(|_| SendError::NotSent("the client could not be built".to_owned()))?;
        let response = client
            .post(call.url.clone())
            .header("content-type", "application/json")
            .header("x-courier-delivery", call.delivery_id.to_string())
            .header("x-courier-timestamp", call.timestamp.to_string())
            .header("x-courier-signature", &call.signature)
            .body(call.body.clone())
            .send()
            .await
            .map_err(|error| {
                // A connection that took too long is both: it never left.
                if error.is_connect() {
                    SendError::NotSent(
                        if error.is_timeout() {
                            "the receiver did not answer in time"
                        } else {
                            "the receiver could not be reached"
                        }
                        .to_owned(),
                    )
                } else if error.is_timeout() {
                    SendError::Unknown("the receiver did not answer in time".to_owned())
                } else {
                    SendError::Unknown("the call failed".to_owned())
                }
            })?;
        Ok(response.status().as_u16())
    }
}

#[derive(sqlx::FromRow)]
struct Due {
    id: Uuid,
    /// `challenge.waiting`, or a courier notice (`courier.live` ...).
    event: String,
    intervention_id: Option<Uuid>,
    organization_id: Option<Uuid>,
    attempts: i32,
    kind: Option<String>,
    purpose: String,
    courier: Option<String>,
    expires_at: Option<Timestamp>,
    still_waiting: bool,
    /// A notice's fixed reason word, its organization's waiting requests, and when the courier
    /// is tried again (the next build round, or the re-check).
    reason: Option<String>,
    request_ids: Vec<Uuid>,
    retry_at: Option<Timestamp>,
    /// A status change (A10): the shipment's new and previous status, and when.
    shipment_status: Option<String>,
    previous_status: Option<String>,
    created_at: Timestamp,
    /// Set by a claim whose outcome was never written (DAF Phase 3, M6).
    sending_since: Option<Timestamp>,
    url: Option<String>,
    key_version: Option<i32>,
    wrapped_key: Option<Vec<u8>>,
    key_nonce: Option<Vec<u8>>,
    ciphertext: Option<Vec<u8>>,
    nonce: Option<Vec<u8>>,
}

/// The most request ids one notice lists.
pub const NOTICE_MAX_REQUESTS: usize = 100;

/// The message for a courier notice (Phase 7.6): the event, the courier's code, a fixed reason
/// word, the receiving organization's own waiting requests (none for the platform's webhook),
/// and when the courier is tried again. Never a name, a number or a failure's text.
pub fn notice(
    event: &str,
    courier: Option<&str>,
    reason: &str,
    request_ids: &[Uuid],
    retry_at: Option<Timestamp>,
) -> Value {
    json!({
        "event": event,
        "courier": courier,
        "reason": reason,
        "request_ids": request_ids.iter().take(NOTICE_MAX_REQUESTS).collect::<Vec<_>>(),
        "retry_at": retry_at,
    })
}

/// The message for a status change (Phase 9, A10): the receiving organization's own active
/// requests on the shipment, and the new and previous status. Never the number, the courier or
/// its words.
pub fn status_notice(
    status: &str,
    previous: Option<&str>,
    request_ids: &[Uuid],
    changed_at: Timestamp,
) -> Value {
    json!({
        "event": "shipment.status_changed",
        "request_ids": request_ids.iter().take(NOTICE_MAX_REQUESTS).collect::<Vec<_>>(),
        "status": status,
        "previous_status": previous,
        "changed_at": changed_at,
    })
}

/// The message for a refused or expiring login (A22): the courier's code and the receiving
/// organization's own requests on it. Never a value, a label or who stored it.
pub fn login_notice(event: &str, courier: Option<&str>, request_ids: &[Uuid]) -> Value {
    json!({
        "event": event,
        "courier": courier,
        "request_ids": request_ids.iter().take(NOTICE_MAX_REQUESTS).collect::<Vec<_>>(),
    })
}

/// The message for a challenge: identifiers only.
pub fn message(
    challenge: Uuid,
    kind: &str,
    purpose: &str,
    courier: Option<&str>,
    expires_at: Timestamp,
    public_url: Option<&str>,
) -> Value {
    // The key stays when there is no address (null): receivers keep the payload they know.
    let answer_url =
        public_url.map(|url| format!("{}/v1/interventions/{challenge}", url.trim_end_matches('/')));
    json!({
        "event": "challenge.waiting",
        "challenge_id": challenge,
        "kind": kind,
        "purpose": purpose,
        "courier": courier,
        "expires_at": expires_at,
        "answer_url": answer_url,
    })
}

/// Wait before try `n` (1-based) after a failed one.
pub(crate) fn backoff(tries: i32) -> i64 {
    [10, 30, 60, 120, 300]
        .get((tries - 1).max(0) as usize)
        .copied()
        .unwrap_or(300)
}

/// Sends the deliveries that are due. Each is claimed (its next try moved on) before it is
/// sent, so two Engines never send the same try. Returns how many were handled.
pub async fn deliver_due(
    pool: &PgPool,
    master: Option<&MasterKey>,
    settings: &DeliverySettings,
    sender: &impl Sender,
) -> Result<usize, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let due = sqlx::query_as::<_, Due>(
        "SELECT d.id, d.event, d.intervention_id, d.organization_id, d.attempts, i.kind,
                CASE WHEN i.repair_task_id IS NULL THEN 'lookup' ELSE 'build' END AS purpose,
                COALESCE(p2.code, p.code, adapter_courier(t.adapter_key)) AS courier, i.expires_at,
                CASE WHEN d.event = 'challenge.waiting'
                     THEN (i.status = 'pending' AND i.expires_at > clock_timestamp())
                     -- A status change is sent as long as its shipment exists (it cascades).
                     WHEN d.event = 'shipment.status_changed' THEN true
                     -- A notice is sent as long as its courier exists.
                     ELSE p2.id IS NOT NULL END AS still_waiting,
                d.reason,
                -- This organization's own waiting requests only; the platform's webhook gets
                -- none (it is no organization's).
                COALESCE((SELECT array_agg(x.id ORDER BY x.id)
                            FROM (SELECT r.id FROM tracking_requests r
                                    JOIN shipments rs ON rs.id = r.shipment_id
                                    JOIN users ru ON ru.id = r.user_id
                                   WHERE d.event <> 'challenge.waiting'
                                     AND (rs.id = d.shipment_id
                                          OR (d.shipment_id IS NULL
                                              AND rs.provider_id = d.provider_id))
                                     AND r.status = 'active'
                                     AND rs.inputs IS NULL  -- a task's run is its user's alone
                                     AND ru.organization_id = d.organization_id
                                   ORDER BY r.id LIMIT $2) x), '{}') AS request_ids,
                CASE WHEN d.event = 'courier.failed' THEN p2.next_round_at
                     WHEN d.event = 'courier.no_online_tracking' THEN p2.recheck_at
                END AS retry_at,
                d.shipment_status, d.previous_status, d.created_at, d.sending_since,
                w.url, w.key_version, w.wrapped_key, w.key_nonce, w.ciphertext, w.nonce
         FROM webhook_deliveries d
         LEFT JOIN human_interventions i ON i.id = d.intervention_id
         LEFT JOIN tracking_jobs j ON j.id = i.job_id
         LEFT JOIN shipments s ON s.id = j.shipment_id
         LEFT JOIN providers p ON p.id = s.provider_id
         LEFT JOIN repair_tasks t ON t.id = i.repair_task_id
         LEFT JOIN providers p2 ON p2.id = d.provider_id
         LEFT JOIN organization_webhooks w ON w.organization_id = d.organization_id
         WHERE d.status = 'pending' AND d.next_attempt_at <= clock_timestamp()
         ORDER BY d.next_attempt_at
         LIMIT $1
         FOR UPDATE OF d SKIP LOCKED",
    )
    .bind(BATCH)
    .bind(NOTICE_MAX_REQUESTS as i64)
    .fetch_all(&mut *tx)
    .await?;
    let mut calls = Vec::new();
    for d in &due {
        // DAF Phase 3 (M6): still claimed after the claim ran out, so an Engine sent it and
        // stopped before it wrote the outcome. The receiver may have it: never sent again.
        if d.sending_since.is_some() {
            sqlx::query(
                "UPDATE webhook_deliveries SET status = 'uncertain', last_error = $2 WHERE id = $1",
            )
            .bind(d.id)
            .bind(UNCERTAIN)
            .execute(&mut *tx)
            .await?;
            tracing::error!(delivery = %d.id, event = %d.event, "webhook delivery uncertain, not sent again");
            continue;
        }
        // What cannot be sent is settled now, without a try.
        let target = 'target: {
            if !d.still_waiting {
                break 'target Err(if d.event == "challenge.waiting" {
                    "the challenge no longer waits"
                } else {
                    "the courier no longer exists"
                });
            }
            match d.organization_id {
                None => match &settings.platform {
                    Some(platform) => {
                        Ok((platform.url.clone(), platform.secret.as_bytes().to_vec()))
                    }
                    None => Err("no platform webhook is set"),
                },
                Some(organization) => {
                    let (Some(url), Some(master)) = (&d.url, master) else {
                        break 'target Err("the organization has no webhook now");
                    };
                    let (
                        Some(key_version),
                        Some(wrapped_key),
                        Some(key_nonce),
                        Some(ciphertext),
                        Some(nonce),
                    ) = (
                        d.key_version,
                        d.wrapped_key.clone(),
                        d.key_nonce.clone(),
                        d.ciphertext.clone(),
                        d.nonce.clone(),
                    )
                    else {
                        break 'target Err("the organization has no webhook now");
                    };
                    let (Ok(key_nonce), Ok(nonce)) = (key_nonce.try_into(), nonce.try_into())
                    else {
                        break 'target Err("the webhook's secret cannot be read");
                    };
                    let sealed = Sealed {
                        key_version,
                        wrapped_key,
                        key_nonce,
                        ciphertext,
                        nonce,
                    };
                    let Ok(secret) = master.open(&sealed, &binding(organization)) else {
                        break 'target Err("the webhook's secret cannot be read");
                    };
                    match check_url(url) {
                        Ok(url) => Ok((url, secret)),
                        Err(problem) => Err(problem),
                    }
                }
            }
        };
        match target {
            Err(reason) => {
                sqlx::query(
                    "UPDATE webhook_deliveries SET status = 'dropped', last_error = $2 WHERE id = $1",
                )
                .bind(d.id)
                .bind(reason)
                .execute(&mut *tx)
                .await?;
            }
            Ok((url, secret)) => {
                let tries = d.attempts + 1;
                // Claimed for longer than the batch can take to send (another Engine must not
                // send the same try meanwhile); the wait for the next try is set after it.
                sqlx::query(
                    "UPDATE webhook_deliveries SET attempts = $2, sending_since = clock_timestamp(),
                            next_attempt_at = clock_timestamp() + $3 * interval '1 second'
                     WHERE id = $1",
                )
                .bind(d.id)
                .bind(tries)
                .bind(CLAIM_S)
                .execute(&mut *tx)
                .await?;
                let payload = match (&d.event[..], d.intervention_id, &d.kind, d.expires_at) {
                    ("challenge.waiting", Some(challenge), Some(kind), Some(expires_at)) => {
                        message(
                            challenge,
                            kind,
                            &d.purpose,
                            d.courier.as_deref(),
                            expires_at,
                            settings.public_url.as_deref(),
                        )
                    }
                    ("shipment.status_changed", _, _, _) => status_notice(
                        d.shipment_status.as_deref().unwrap_or("UNKNOWN"),
                        d.previous_status.as_deref(),
                        &d.request_ids,
                        d.created_at,
                    ),
                    (event @ ("login.refused" | "login.expiring"), _, _, _) => {
                        login_notice(event, d.courier.as_deref(), &d.request_ids)
                    }
                    (event, _, _, _) => notice(
                        event,
                        d.courier.as_deref(),
                        d.reason.as_deref().unwrap_or("build_failed"),
                        &d.request_ids,
                        d.retry_at,
                    ),
                };
                let body = serde_json::to_vec(&payload).unwrap_or_default();
                let timestamp = time::OffsetDateTime::now_utc().unix_timestamp();
                let signature = signature(&secret, timestamp, &body);
                calls.push((
                    d.id,
                    tries,
                    Outgoing {
                        url,
                        body,
                        delivery_id: d.id,
                        timestamp,
                        signature,
                    },
                ));
            }
        }
    }
    tx.commit().await?;

    // Sent side by side: one receiver that never answers must not hold up everybody else's.
    let outcomes =
        futures_util::future::join_all(calls.iter().map(|(_, _, call)| sender.send(call))).await;
    for ((id, tries, _), outcome) in calls.iter().zip(outcomes) {
        let (status, error) = match outcome {
            Ok(code) if (200..300).contains(&code) => ("sent", None),
            Ok(code) => (
                if *tries >= MAX_TRIES {
                    "failed"
                } else {
                    "pending"
                },
                Some(format!("the receiver answered HTTP {code}")),
            ),
            Err(reason) => (
                if *tries >= MAX_TRIES {
                    "failed"
                } else {
                    "pending"
                },
                Some(reason),
            ),
        };
        if let Some(error) = &error {
            tracing::warn!(delivery = %id, tries, %error, "webhook not delivered");
        }
        sqlx::query(
            "UPDATE webhook_deliveries SET status = $2, last_error = $3, sending_since = NULL,
                    sent_at = CASE WHEN $2 = 'sent' THEN clock_timestamp() END,
                    next_attempt_at = clock_timestamp() + $4 * interval '1 second'
             WHERE id = $1 AND status = 'pending' AND attempts = $5",
        )
        .bind(id)
        .bind(status)
        .bind(error.map(|e| e.chars().take(200).collect::<String>()))
        .bind(backoff(*tries))
        // Only this try's outcome: if the claim ran out and another Engine took the delivery
        // again, its newer try is not overwritten.
        .bind(*tries)
        .execute(pool)
        .await?;
    }
    Ok(due.len())
}

/// Why a delivery is `uncertain` (DAF Phase 3, M6).
pub const UNCERTAIN: &str =
    "sent, but the Engine stopped before it recorded the answer; not sent again";

/// Sends due webhook deliveries every few seconds until shutdown.
pub async fn run_deliveries(
    pool: PgPool,
    secrets: Option<Arc<PgSecretStore>>,
    settings: DeliverySettings,
    shutdown: CancellationToken,
) {
    let sender = HttpSender::default();
    let mut rounds: u64 = 0;
    loop {
        // Now and then, settled deliveries older than a week go.
        if rounds.is_multiple_of(1200)
            && let Err(error) = sqlx::query(
                "DELETE FROM webhook_deliveries
                 WHERE status <> 'pending' AND created_at < now() - $1 * interval '1 day'",
            )
            .bind(KEEP_DAYS)
            .execute(&pool)
            .await
        {
            tracing::error!(%error, "old webhook deliveries could not be deleted");
        }
        rounds += 1;
        let master = secrets.as_deref().map(PgSecretStore::master);
        match deliver_due(&pool, master, &settings, &sender).await {
            Ok(handled) if handled as i64 == BATCH => continue,
            Ok(_) => {}
            Err(error) => tracing::error!(%error, "webhook deliveries failed"),
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_pass() {
        for private in [
            "0.0.0.0",
            "10.1.2.3",
            "127.0.0.1",
            "100.64.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.8",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.9",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::127.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b:1::1",
            "2002:7f00:1::",
            "2001::1",
            "2001:db8::1",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "100::1",
            "192.31.196.1",
            "192.52.193.1",
            "192.175.48.1",
            "2001:2::1",
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
        for public in [
            "8.8.8.8",
            "1.1.1.1",
            "172.32.0.1",
            "100.128.0.1",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2002:808:808::",
            "2606:4700::1111",
        ] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn webhook_addresses_must_be_public_https_names() {
        assert!(check_url("https://hooks.example.com/courier?x=1").is_ok());
        assert!(check_url("https://hooks.example.com:8443/x").is_ok());
        for bad in [
            "https://hooks.example.com:22/",
            "https://hooks.example.com:5432/",
            "http://hooks.example.com/",
            "https://127.0.0.1/",
            "https://[::1]/",
            "https://localhost/",
            "https://intranet/",
            "https://printer.local/",
            "https://db.internal/",
            "https://user:pw@hooks.example.com/",
            "https://hooks.example.com/#x",
            "ftp://hooks.example.com/",
            "https://0x7f000001/",
            "https://2130706433/",
        ] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
        assert!(check_url(&format!("https://hooks.example.com/{}", "a".repeat(500))).is_err());
    }

    #[test]
    fn the_signature_is_hmac_sha256_over_timestamp_and_body() {
        // RFC 4231 test case 2 shape: a known key and message.
        let sig = signature(b"Jefe", 1, b"what do ya want for nothing?");
        assert!(sig.starts_with("sha256=") && sig.len() == 7 + 64);
        assert_ne!(sig, signature(b"Jefe", 2, b"what do ya want for nothing?"));
        assert_ne!(sig, signature(b"Jeff", 1, b"what do ya want for nothing?"));
        let mut mac = <hmac::Hmac<sha2::Sha256> as KeyInit>::new_from_slice(b"Jefe").unwrap();
        mac.update(b"what do ya want for nothing?");
        assert_eq!(
            hex::encode(mac.finalize().into_bytes()),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn a_courier_notice_carries_identifiers_and_a_reason_word_only() {
        let ids: Vec<Uuid> = (0..150).map(|_| Uuid::now_v7()).collect();
        let at = Timestamp::from(time::OffsetDateTime::UNIX_EPOCH);
        let n = notice(
            "courier.failed",
            Some("acme"),
            "build_failed",
            &ids,
            Some(at),
        );
        let keys: Vec<&String> = n.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            ["courier", "event", "reason", "request_ids", "retry_at"]
        );
        assert_eq!(
            n["request_ids"].as_array().unwrap().len(),
            NOTICE_MAX_REQUESTS
        );
        let none = notice("courier.live", Some("acme"), "live", &[], None);
        assert_eq!(none["request_ids"], json!([]));
        assert!(none["retry_at"].is_null());
    }

    #[test]
    fn status_and_login_notices_carry_identifiers_and_status_words_only() {
        let ids = [Uuid::now_v7()];
        let at = Timestamp::from(time::OffsetDateTime::UNIX_EPOCH);
        let status = status_notice("DELIVERED", Some("IN_TRANSIT"), &ids, at);
        let keys: Vec<&String> = status.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "changed_at",
                "event",
                "previous_status",
                "request_ids",
                "status"
            ]
        );
        let login = login_notice("login.refused", Some("acme"), &ids);
        let keys: Vec<&String> = login.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["courier", "event", "request_ids"]);
    }

    #[test]
    fn the_message_carries_identifiers_only() {
        let id = Uuid::now_v7();
        let at = Timestamp::from(time::OffsetDateTime::UNIX_EPOCH);
        let m = message(
            id,
            "otp",
            "lookup",
            Some("acme"),
            at,
            Some("https://courier.example.com/"),
        );
        let keys: Vec<&String> = m.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "answer_url",
                "challenge_id",
                "courier",
                "event",
                "expires_at",
                "kind",
                "purpose"
            ]
        );
        assert_eq!(
            m["answer_url"],
            format!("https://courier.example.com/v1/interventions/{id}")
        );
        let without = message(id, "otp", "lookup", None, at, None);
        assert!(without.as_object().unwrap().contains_key("answer_url"));
        assert!(without["answer_url"].is_null());
    }
}
