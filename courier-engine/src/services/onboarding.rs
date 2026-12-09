//! Phase 12: a courier added before it has an adapter, and its adapter built by the AI.
//!
//! 1. An organization's admin or a platform admin adds a courier: its name, an
//!    address (its tracking page, website or API), notes, and the login or API key they were
//!    given, if any. Whether it is tracked through an API or its website is for the AI to find
//!    out (Phase 13). A row inserted straight into `providers` with status 'building' works too.
//! 2. [`open_build_tasks`] (run by the polling scheduler) sees a courier in 'building' with
//!    no adapter and no open task, and asks the AI repair service for an adapter.
//! 3. The AI's adapter arrives with a migration that inserts the adapter row and sets the
//!    courier 'live'. Tracking requests that waited start by themselves.
//! 4. After three failed tries the courier is 'failed'. A new round of three tries starts by
//!    itself after 1, 3 and 7 days while somebody waits on it (Phase 7.4); `admin
//!    retry-provider` starts one at once.
//! 5. A courier with no website of its own, or whose site has no tracking, is marked
//!    'no_online_tracking' (by the search, the AI or a platform admin; Phase 7.1): nothing is
//!    built, its users are told plainly and may record what the courier tells them by phone
//!    (Phase 7.2), and it is looked at again after 60 days while somebody waits on it.
//!
//! Added by its name only (no tracking address), its site is found first and approved by a
//! platform admin (Phase 1 of the Review_1 features; see [`crate::services::discovery`]).
//!    The adapter is proposed in a pull request (S4) and may wait for a person's review as
//!    long as it takes; a pull request closed without merging fails the courier
//!    ([`crate::services::repairs::not_merged`]).
//!
//! The Engine still runs no AI and no generated code: it only records the courier and opens
//! tasks, as for repairs.

use serde_json::json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::credentials::{self, Audit, CredentialError, SecretFields, SecretStore, audit};
use super::intake;
use super::repairs::{self, NewProvider, RequestError, valid_code, valid_host};

/// What a user's link to a paste site or a file-sharing host is answered (Phase 6).
pub const PASTE_LINK: &str = "link: links to paste or file-sharing sites are not used";

/// Tries per round before a courier is marked failed.
pub const MAX_BUILD_TRIES: i64 = 3;
/// Why a round ended after two builds that made no progress the same way (2026-12-09).
pub const STALLED_FAILURE: &str = "two builds in a row ended the same way without a passing \
     trial; the next round starts by itself later";
/// A courier whose adapter's pull request was merged but which no worker has registered this
/// long after is marked failed: the automatic update is most likely not running (bug fixes 2,
/// item 4). It still goes live by itself if the adapter arrives later. There is no limit while
/// the pull request waits for review.
pub const DEPLOY_WAIT_HOURS: i32 = 6;
/// After a failed try the next one waits this long (the site may be down for a moment).
/// There is no daily limit on new couriers (the owner's decision, Phase 3): the cost of
/// building them is bounded by the optional AI token caps (`services::spend`).
pub const RETRY_AFTER_MINUTES: i32 = crate::retry_after_minutes!();
/// A build round that failed starts again by itself after these many days (rounds 2, 3 and 4;
/// Phase 7.4): a courier's site may be down for a day, a model may do better next time. After
/// the last the courier stays failed until an admin retries it. Each round spends its normal
/// `MAX_BUILD_TRIES`, and a round starts only while somebody waits on the courier.
pub const ROUND_WAIT_DAYS: [i32; 3] = [1, 3, 7];

/// Days before a courier with no online tracking is looked at again, while somebody waits on
/// it (Phase 7.1): a courier may put tracking online later. Set at start from
/// `ENGINE_NO_TRACKING_RECHECK_DAYS` (30-365).
pub const DEFAULT_RECHECK_DAYS: i32 = 60;
static RECHECK_DAYS: std::sync::atomic::AtomicI32 =
    std::sync::atomic::AtomicI32::new(DEFAULT_RECHECK_DAYS);

/// Sets the re-check wait (the configuration was checked at start; kept in 30-365 here too).
pub fn set_recheck_days(days: i32) {
    RECHECK_DAYS.store(days.clamp(30, 365), std::sync::atomic::Ordering::Relaxed);
}

/// The re-check wait in days.
pub fn recheck_days() -> i32 {
    RECHECK_DAYS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Why a courier has no online tracking, in fixed words (shown to platform admins only).
pub const NO_OWN_SITE: &str = "no website of its own was found";
pub const NO_TRACKING_ON_SITE: &str = "its website shows no way to track a consignment";
pub const AGENT_NO_TRACKING: &str = "the AI found no tracking on its website";
pub const ADMIN_NO_TRACKING: &str = "marked by an administrator";
/// What an open task of a courier an admin marked no online tracking ends with.
pub const ENDED_BY_NO_TRACKING: &str = "marked no online tracking by an administrator";

/// Who adds the courier.
#[derive(Debug, Clone, Copy)]
pub struct Adder {
    pub user_id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
    pub is_admin: bool,
}

/// A courier as somebody describes it.
#[derive(Debug, Clone, Default)]
pub struct NewCourier {
    /// Derived from the name when not given.
    pub code: Option<String>,
    pub name: String,
    /// `api` or `scrape` if the adder happens to know; usually not given: the AI finds out
    /// how the courier is tracked, and its adapter's migration records it.
    pub method: Option<String>,
    /// The tracking page, website or API address the AI starts from. Empty: not known; the
    /// courier's site is searched for and approved by a platform admin first (discovery).
    pub tracking_url: String,
    /// Further hosts it may contact, beside the tracking address's own.
    pub hosts: Vec<String>,
    pub notes: String,
    /// Its API or website needs a login even if none is given now.
    pub needs_login: bool,
    /// The login (email, password, API key ...), stored encrypted for the adder's
    /// organization (or as the platform's login when an admin adds it).
    pub login: Option<SecretFields>,
    pub sample: Option<String>,
    /// A link a requester gave with a tracking request (Phase 3), its readable part only.
    /// The courier then waits for a platform admin to approve it as its site, as a found one
    /// does: a requester's link never skips that.
    pub site_link: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum OnboardError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("a courier with the code '{0}' exists already")]
    Exists(String),
    #[error("logins cannot be stored: the Engine has no CREDENTIAL_MASTER_KEY")]
    NoMasterKey,
    #[error(transparent)]
    Credential(#[from] CredentialError),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

#[derive(Debug, Clone)]
pub struct Added {
    pub code: String,
    pub provider_id: Uuid,
    /// Added without an address: its site is searched for first.
    pub discovery: bool,
}

/// A code from a name: its letters and digits in lower case, starting with a letter.
pub fn code_from_name(name: &str) -> Option<String> {
    let code: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .skip_while(char::is_ascii_digit)
        .take(30)
        .collect();
    valid_code(&code).then_some(code)
}

/// The host of an http(s) address, in lower case.
///
/// The address must be plain ASCII without spaces, and its authority exactly the host and
/// perhaps a port. With a user part readers disagree on the host: in
/// `http://c.example@169.254.169.254:80@c.example/` this took the host after the last `@` while
/// the AI service's net approved `169.254.169.254:80` (5a). The AI service applies the same rule.
pub fn host_of(url: &str) -> Option<String> {
    if !url.is_ascii()
        || url
            .chars()
            .any(|c| c.is_ascii_control() || c == ' ' || c == '\\')
    {
        return None;
    }
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.contains(['@', '\\']) {
        return None;
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if port.is_some_and(|p| {
        p.len() > 5
            || !p.bytes().all(|b| b.is_ascii_digit())
            || !matches!(p.parse::<u32>(), Ok(1..=65535))
    }) {
        return None;
    }
    let host = host.to_ascii_lowercase();
    valid_host(&host).then_some(host)
}

/// A host a user may name: a public DNS name, not an IP address and not an internal name
/// (the AI and the adapter must never be pointed into the deployment's own network).
pub(crate) fn public_host(host: &str) -> bool {
    valid_host(host)
        && host.parse::<std::net::IpAddr>().is_err()
        && host
            .rsplit('.')
            .next()
            .is_some_and(|tld| tld.chars().any(|c| c.is_ascii_lowercase()))
        && !names_an_address(host)
        && ![
            ".local",
            ".internal",
            ".localhost",
            ".lan",
            ".home",
            ".corp",
            ".intranet",
        ]
        .iter()
        .any(|suffix| host.ends_with(suffix))
}

/// A name made to resolve to the address written in it (`127.0.0.1.nip.io`,
/// `app-10-0-0-1.sslip.io`), or of a service that answers with this machine for any name
/// (bug fixes 4c4). The adapters and the AI's fetches check every address they connect to;
/// this refuses such a name when the courier is added, with a clear answer.
fn names_an_address(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').collect();
    let octet = |s: &str| !s.is_empty() && s.len() <= 3 && s.bytes().all(|b| b.is_ascii_digit());
    let dotted = labels.windows(4).any(|w| w.iter().all(|l| octet(l)));
    let dashed = labels.iter().any(|label| {
        let parts: Vec<&str> = label.split('-').collect();
        parts.windows(4).any(|w| w.iter().all(|p| octet(p)))
    });
    const RESOLVE_ANYTHING: [&str; 9] = [
        "nip.io",
        "sslip.io",
        "xip.io",
        "traefik.me",
        "localtest.me",
        "lvh.me",
        "vcap.me",
        "localho.st",
        "nip.direct",
    ];
    dotted
        || dashed
        || RESOLVE_ANYTHING
            .iter()
            .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

/// The rules of the AI service's templates (`scaffold.valid_name`), which write the name into
/// SQL and a YAML comment: no quotes or backslashes, and no control, format, private or
/// unassigned character, no line or paragraph separator and no space but " ". YAML takes
/// U+2028 as a line break: a name wrote a service of its own into the Compose file (5a).
/// Whether the search for a courier's site has something to match: the AI service matches
/// the name's Latin letters and digits against domains and pages. Plain ASCII is asked for:
/// a name made only of accented letters needs its address (the service would fold the
/// accents, but such names are rare enough not to fold them here too).
pub(crate) fn searchable_name(name: &str) -> bool {
    name.chars().any(|c| c.is_ascii_alphanumeric())
}

pub(crate) fn valid_name(name: &str) -> bool {
    use unicode_properties::{GeneralCategory as G, UnicodeGeneralCategory};
    let name = name.trim();
    !name.is_empty()
        // Characters, as the AI service counts: 100 Tamil letters are 300 bytes.
        && name.chars().count() <= 100
        && !name.contains(['\'', '"', '\\'])
        && !name.chars().any(|c| {
            // Zero-width non-joiner and joiner are part of how Indian scripts are written.
            !matches!(c, '\u{200c}' | '\u{200d}')
                && matches!(
                    c.general_category(),
                    G::Control
                        | G::Format
                        | G::Surrogate
                        | G::PrivateUse
                        | G::Unassigned
                        | G::LineSeparator
                        | G::ParagraphSeparator
                )
                || (c.is_whitespace() && c != ' ')
        })
}

/// Adds a courier in 'building' and asks for its adapter at once.
pub async fn add_courier<S: SecretStore>(
    pool: &PgPool,
    store: Option<&S>,
    adder: Adder,
    input: NewCourier,
) -> Result<Added, OnboardError> {
    if !valid_name(&input.name) {
        return Err(OnboardError::Invalid(
            "name: 1-100 characters, without quotes, backslashes or line breaks",
        ));
    }
    let method = input
        .method
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty());
    if method.is_some_and(|m| !matches!(m, "api" | "scrape" | "browser")) {
        return Err(OnboardError::Invalid(
            "method: leave it out (the AI finds out), or api, scrape or browser",
        ));
    }
    let given_url = input.tracking_url.trim();
    // Characters, as the message says and as PostgreSQL's length() counts (audit L7).
    if given_url.chars().count() > 500 {
        return Err(OnboardError::Invalid(
            "tracking_url: at most 500 characters",
        ));
    }
    // Phase 6 (the critique's leak): only scheme, host, port and path are kept readable; the
    // query and fragment can hold a customer's key and are stored encrypted.
    let (url, url_rest) = if given_url.is_empty() {
        (String::new(), String::new())
    } else {
        intake::split_url_keep_path(given_url).ok_or(OnboardError::Invalid(
            "tracking_url: the http(s) address of the courier's tracking page, website or API, \
             on a public host",
        ))?
    };
    let url = url.as_str();
    // No address: the courier's site is searched for first (discovery). Hosts belong to an
    // address; without one there is nothing they could add to.
    let discover = url.is_empty();
    if discover && input.hosts.iter().any(|h| !h.trim().is_empty()) {
        return Err(OnboardError::Invalid(
            "hosts: give them together with tracking_url (without it, the courier's site is \
             searched for and approved by a platform admin)",
        ));
    }
    let site_link = input
        .site_link
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty());
    if let Some(link) = site_link
        && (!discover
            || link.chars().count() > 500
            || host_of(link).filter(|h| public_host(h)).is_none())
    {
        return Err(OnboardError::Invalid(
            "link: the http(s) address of the courier's site, on a public host",
        ));
    }
    if site_link
        .and_then(host_of)
        .is_some_and(|h| super::psl::paste_or_file_host(&h))
    {
        return Err(OnboardError::Invalid(PASTE_LINK));
    }
    if discover && site_link.is_none() && !searchable_name(&input.name) {
        return Err(OnboardError::Invalid(
            "tracking_url: needed for a name without Latin letters or digits (the search for \
             the courier's site matches the name in Latin letters)",
        ));
    }
    let own_host = if discover {
        None
    } else {
        Some(host_of(url).filter(|h| public_host(h)).ok_or(OnboardError::Invalid(
            "tracking_url: the http(s) address of the courier's tracking page, website or API, \
             on a public host",
        ))?)
    };
    let code = match input
        .code
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        Some(code) if valid_code(code) => code.to_string(),
        Some(_) => {
            return Err(OnboardError::Invalid(
                "code: 1-30 lowercase letters and digits, starting with a letter, and not \
                 india or tables (the names of shared adapter modules)",
            ));
        }
        None => code_from_name(&input.name).ok_or(OnboardError::Invalid(
            "code: the name has no letters to make a code from; give a code",
        ))?,
    };
    let mut hosts: Vec<String> = own_host.into_iter().collect();
    for host in input.hosts.iter().filter(|_| !discover) {
        let host = host.trim().to_ascii_lowercase();
        if !public_host(&host) {
            return Err(OnboardError::Invalid(
                "hosts: public host names such as api.example.com (no scheme, no path, \
                 no IP address, no internal name)",
            ));
        }
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    if hosts.len() > 5 {
        return Err(OnboardError::Invalid("hosts: at most five"));
    }
    let notes = input.notes.trim();
    if notes.chars().count() > 4000 {
        return Err(OnboardError::Invalid("notes: at most 4000 characters"));
    }
    let notes = if notes.is_empty() && !discover {
        format!("Tracked at {url}")
    } else {
        notes.to_string()
    };
    if input
        .sample
        .as_ref()
        .is_some_and(|s| s.chars().count() > 100_000)
    {
        return Err(OnboardError::Invalid("sample: at most 100000 characters"));
    }
    if let Some(login) = &input.login {
        credentials::validate_secret(login)?;
        if store.is_none() {
            return Err(OnboardError::NoMasterKey);
        }
    }
    // The address's query is stored encrypted, like a login.
    if !url_rest.is_empty() && store.is_none() {
        return Err(OnboardError::NoMasterKey);
    }

    let mut tx = pool.begin().await?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM providers WHERE code = $1)
             OR EXISTS (SELECT 1 FROM adapters WHERE key = $1)",
    )
    .bind(&code)
    .fetch_one(&mut *tx)
    .await?;
    if exists {
        return Err(OnboardError::Exists(code));
    }
    let provider_id = Uuid::now_v7();
    let inserted = sqlx::query(
        "INSERT INTO providers
             (id, code, name, tracking_method, timeout_ms, queue_wait_max_ms, result_grace_ms,
              max_attempts, retry_base_ms, retry_max_ms, requires_credential, credential_mode,
              min_dispatch_interval_ms, status, tracking_url, hosts, notes, added_by,
              added_by_organization, build_started_at, build_sample, discovery,
              discovered_url, discovery_evidence, site_approved_by, domain)
         VALUES ($1, $2, $3, $4::tracking_method, 20000, 900000, 30000, 3, 5000, 300000, $5,
                 CASE WHEN $5 THEN 'required' ELSE 'optional' END,
                 2000, 'building', NULLIF($6, ''), $7, NULLIF($8, ''), $9, $10, now(), $11,
                 CASE WHEN $12 THEN 'searching' END,
                 $13,
                 CASE WHEN $13::text IS NOT NULL THEN
                      jsonb_build_object('source', 'requester', 'note',
                          'a user gave this link; check it before approving') END,
                 -- The adder's own address: a platform admin's is approved; an organization
                 -- admin's is only that organization's word (Phase 3).
                 CASE WHEN $12 THEN NULL WHEN $14 THEN 'admin' ELSE 'adder' END,
                 -- Its registrable domain opens to the AI only on a platform admin's word
                 -- (Phase 4); an organization admin's address keeps its exact hosts.
                 CASE WHEN NOT $12 AND $14 THEN $15 END)",
    )
    .bind(provider_id)
    .bind(&code)
    .bind(input.name.trim())
    .bind(method)
    // Whether every lookup needs a login: when the adder says so, or when the login given is
    // the platform's (an admin's), which everyone uses. An organization's own login alone is
    // its own: it made the courier demand a login of every other organization, which got 409
    // although the courier may work without one (bug fixes 4c1; decided by the owner).
    .bind(input.needs_login || (input.login.is_some() && adder.organization_id.is_none()))
    .bind(url)
    .bind(&hosts)
    .bind(&notes)
    .bind(adder.user_id)
    .bind(adder.organization_id)
    .bind(&input.sample)
    .bind(discover)
    .bind(site_link)
    .bind(adder.is_admin)
    .bind(hosts.first().and_then(|h| super::psl::domain_for_host(h)))
    .execute(&mut *tx)
    .await;
    match inserted {
        // Added by someone else at the same moment, after the check above (bug fixes 4c4:
        // the unique code answered 500).
        Err(error) if crate::db::is_unique_violation(&error) => {
            return Err(OnboardError::Exists(code));
        }
        other => {
            other?;
        }
    }
    if !url_rest.is_empty()
        && let Some(store) = store
    {
        // Same transaction: the courier never exists with its address cut and the rest lost.
        credentials::seal_for_provider(&mut tx, store, provider_id, &url_rest).await?;
    }
    if let Some(link) = site_link {
        // Phase 9: a requester's link is one more candidate, checked like the search's and
        // proved by the build; nobody approves it. One that fails the checks is left aside and
        // the site is searched for by the name.
        super::discovery::take_user_link(&mut tx, provider_id, input.name.trim(), link).await?;
    }
    // The name it was added by finds it again in any spelling (`intake::match_courier`).
    let alias = super::intake::normalise(input.name.trim()).key;
    if !alias.is_empty() {
        sqlx::query(
            "INSERT INTO provider_aliases (normalized, provider_id) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(&alias)
        .bind(provider_id)
        .execute(&mut *tx)
        .await?;
    }
    audit(
        &mut tx,
        Audit {
            actor_type: if adder.is_admin { "admin" } else { "user" },
            actor_id: adder.user_id.map(|id| id.to_string()),
            action: "provider.added",
            allowed: true,
            provider_id: Some(provider_id),
            details: Some(json!({ "code": code, "method": method, "hosts": hosts,
                                  "organization_id": adder.organization_id,
                                  "login": input.login.is_some(), "discovery": discover,
                                  "link_given": site_link.is_some() })),
            ..Audit::default()
        },
    )
    .await?;
    // The login is stored in the same transaction: committed as 'building' without it, the
    // background loop could open the build task in between and tell the AI there is no
    // login (found by the end-to-end test while doing bug fixes 2).
    if let (Some(login), Some(store)) = (&input.login, store) {
        let organization = if adder.is_admin {
            None
        } else {
            adder.organization_id
        };
        let actor = if adder.is_admin { "admin" } else { "user" };
        credentials::set_credential_in(
            &mut tx,
            store,
            &code,
            "login",
            login,
            organization,
            credentials::Actor {
                kind: actor,
                user_id: adder.user_id,
            },
        )
        .await?;
    }
    tx.commit().await?;
    // The courier is added: a failure to ask for its build now must not answer 500 (bug fixes
    // 4c4: the caller tried again and got 409). The background loop asks again shortly.
    if let Err(error) = open_build_tasks(pool).await {
        tracing::error!(%error, %code, "the build of an added courier is asked for later");
    }
    Ok(Added {
        code,
        provider_id,
        discovery: discover,
    })
}

#[derive(sqlx::FromRow)]
struct Building {
    id: Uuid,
    code: String,
    name: String,
    method: Option<String>,
    tracking_url: Option<String>,
    hosts: Vec<String>,
    notes: Option<String>,
    requires_credential: bool,
    sample: Option<String>,
    domain: Option<String>,
    verify_site: bool,
    site_trusted: bool,
    failed: i64,
    last_failure: Option<String>,
    waiting: bool,
    login: bool,
    credential_mode: String,
    doc_hosts: Vec<String>,
    has_link: bool,
    review_notes: Option<String>,
    stalled_twice: bool,
}

/// Opens a new-adapter task for every courier that is being built and has none open, marks
/// couriers with an adapter 'live' and couriers that failed too often 'failed'. Returns how
/// many tasks it opened. Safe to run from several Engine instances at once.
pub async fn open_build_tasks(pool: &PgPool) -> Result<usize, sqlx::Error> {
    // Re-checks and automatic rounds that are due, and live couriers left without an adapter,
    // become builds first, so this same pass opens their tasks.
    start_rechecks(pool).await?;
    start_due_rounds(pool).await?;
    start_live_without_adapter(pool).await?;
    // An adapter that arrived without setting the status (an older migration) still counts.
    // A courier marked failed because its merged adapter was not deployed in time goes live
    // too, once it is; so does one marked as having no online tracking that got an adapter
    // after all (a person wrote one). Going live clears what a re-check or a round needs.
    sqlx::query(
        "UPDATE providers p SET status = 'live', build_failure = NULL, updated_at = now(),
                no_tracking_reason = NULL, no_tracking_by = NULL, no_tracking_since = NULL,
                recheck_at = NULL, next_round_at = NULL, review_notes = NULL
          WHERE (p.status IN ('building', 'no_online_tracking')
                 OR (p.status = 'failed'
                     AND EXISTS (SELECT 1 FROM repair_tasks t
                                  WHERE t.adapter_key = p.code AND t.kind = 'new_provider'
                                    AND t.status = 'published' AND t.merged_at IS NOT NULL)))
            AND EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = p.id)",
    )
    .execute(pool)
    .await?;
    let undeployed: Vec<(Uuid, String)> = sqlx::query_as(
        "UPDATE providers p SET status = 'failed', updated_at = now(), next_round_at = NULL,
                build_failure = 'the adapter was merged ' || $1 || ' hours ago but no worker has '
                    || 'registered it: check that the automatic update (make auto-update) is running. '
                    || 'The courier goes live by itself once the adapter is deployed.'
          WHERE p.status = 'building'
            AND NOT EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = p.id)
            AND EXISTS (SELECT 1 FROM repair_tasks t
                         WHERE t.adapter_key = p.code AND t.kind = 'new_provider'
                           AND t.status = 'published'
                           AND t.merged_at < now() - make_interval(hours => $1)
                           -- This build round's only: after `admin retry-provider` or a new
                           -- login the old merged task must not fail the new round at once
                           -- (bug fixes 3c).
                           AND t.created_at >= COALESCE(p.build_started_at, p.created_at))
         RETURNING p.id, p.code",
    )
    .bind(DEPLOY_WAIT_HOURS)
    .fetch_all(pool)
    .await?;
    for (provider_id, code) in undeployed {
        tracing::warn!(%provider_id, courier = %code, "merged adapter not deployed in time; courier marked failed");
    }
    open_discovery_tasks(pool).await?;

    let due = sqlx::query_as::<_, Building>(concat!(
        "SELECT p.id, p.code, p.name, p.tracking_method::text AS method, p.tracking_url, p.hosts,
                p.notes, p.requires_credential, p.build_sample AS sample, p.domain,
                p.site_approved_by IS NOT DISTINCT FROM 'auto' AS verify_site,
                -- Set by the operator (a row in the database) or a platform admin, never by a
                -- search or an organization (2026-12-09).
                (p.site_approved_by IS NULL OR p.site_approved_by = 'admin') AS site_trusted,
                (SELECT count(*) FROM repair_tasks t
                  WHERE t.adapter_key = p.code AND t.kind = 'new_provider' AND t.status = 'failed'
                    AND NOT t.no_online_tracking
                    -- A dry run (nothing pushed on purpose) is no failed try (2026-12-09).
                    AND NOT t.dry_run
                    -- A build stopped by the day's AI token cap, or by the repair service
                    -- not reaching the internet, is not the courier's failure.
                    AND t.failure_reason IS DISTINCT FROM $2
                    AND t.failure_reason IS DISTINCT FROM '",
        crate::network_unreachable_failure!(),
        "'
                    AND t.created_at >= COALESCE(p.build_started_at, p.created_at)) AS failed,
                (SELECT t.failure_reason FROM repair_tasks t
                  WHERE t.adapter_key = p.code AND t.kind = 'new_provider' AND t.status = 'failed'
                  ORDER BY t.finished_at DESC NULLS LAST LIMIT 1) AS last_failure,
                EXISTS (SELECT 1 FROM repair_tasks t
                         WHERE t.adapter_key = p.code AND t.kind = 'new_provider'
                           AND t.status = 'failed' AND NOT t.dry_run
                           AND t.created_at >= COALESCE(p.build_started_at, p.created_at)
                           AND ",
        crate::next_try_at!("t", "$1"),
        " > now()) AS waiting,
                EXISTS (SELECT 1 FROM provider_credentials c
                         WHERE c.provider_id = p.id AND c.revoked_at IS NULL
                           AND c.refused_at IS NULL AND c.held_at IS NULL
                           -- One the build may use (bug fixes 4c1), as login_for_repair.
                           AND (c.organization_id IS NULL
                                OR c.organization_id = p.added_by_organization)) AS login,
                p.credential_mode, p.doc_hosts,
                -- A hidden part the build may fetch (`/repair-tasks/{id}/link`): the admin's
                -- address's query, or a requester's link stored with a login the build may use.
                (p.tracking_url_rest IS NOT NULL
                 OR EXISTS (SELECT 1 FROM provider_credentials c
                             WHERE c.provider_id = p.id AND c.revoked_at IS NULL
                               AND c.held_at IS NULL AND c.origin = 'requester'
                               AND (c.organization_id IS NULL
                                    OR c.organization_id = p.added_by_organization))) AS has_link,
                p.review_notes,
                -- The last two failed builds of this round both ended without a passing trial,
                -- the same way, for the same site (2026-12-09).
                (SELECT count(*) = 2 AND count(DISTINCT x.stalled) = 1 AND count(DISTINCT x.hosts) = 1
                   FROM (SELECT t.stalled, t.request->'hosts' AS hosts FROM repair_tasks t
                          WHERE t.adapter_key = p.code AND t.kind = 'new_provider'
                            AND t.status = 'failed' AND NOT t.dry_run
                            AND t.created_at >= COALESCE(p.build_started_at, p.created_at)
                          ORDER BY t.finished_at DESC NULLS LAST, t.id DESC LIMIT 2) x
                  WHERE x.stalled IS NOT NULL) AS stalled_twice
           FROM providers p
          WHERE p.status = 'building' AND p.enabled
            -- A host the AI asked for waits for a platform admin (Phase 6). A user's link
            -- outside the domain does not hold the build up: it goes on without it.
            AND NOT (p.pending_host IS NOT NULL AND p.pending_host_source = 'agent')
            -- A courier whose site is still searched for or waits for approval is not built.
            AND (p.discovery IS NULL OR p.discovery = 'approved')
            -- A site the system chose is proved by the build with a requester's number
            -- (Phase 9): it is built only while a request waits with a number the site has not
            -- already said it does not know. A courier asked for by its name only waits for one.
            AND (p.site_approved_by IS DISTINCT FROM 'auto' OR p.site_proven_at IS NOT NULL
                 OR EXISTS (SELECT 1 FROM tracking_requests r JOIN shipments s ON s.id = r.shipment_id
                             WHERE s.provider_id = p.id AND r.status = 'active'
                               AND s.archived_at IS NULL
                               -- A phone number or e-mail (A16) is never a trial number, so it
                               -- cannot prove a site: the build would run without a requester's
                               -- number (review of Phase 9).
                               AND s.access_scope NOT LIKE 'priv:%'
                               AND NOT (s.number_key = ANY(p.proof_numbers))))
            -- Nor while any task of it is open (a discovery task finishing, say).
            AND NOT EXISTS (SELECT 1 FROM repair_tasks t
                             WHERE t.adapter_key = p.code AND t.status IN ('pending', 'running'))
            AND NOT EXISTS (SELECT 1 FROM repair_tasks t
                             WHERE t.adapter_key = p.code AND t.kind = 'new_provider'
                               AND (t.status IN ('pending', 'running')
                                    -- A dry run's build is done for this round too: it is
                                    -- not built again and again (2026-12-09).
                                    OR ((t.status = 'published' OR (t.status = 'failed' AND t.dry_run))
                                        AND t.created_at >= COALESCE(p.build_started_at, p.created_at))))"
    ))
    .bind(RETRY_AFTER_MINUTES)
    .bind(repairs::TOKEN_CAP_FAILURE)
    .fetch_all(pool)
    .await?;

    let mut opened = 0;
    for courier in due {
        if courier.failed >= MAX_BUILD_TRIES {
            give_up(pool, courier.id, courier.last_failure.as_deref(), true).await?;
            continue;
        }
        if courier.stalled_twice && courier.failed >= 2 {
            // Two builds in a row got nowhere the same way (2026-12-09: Delhivery's three
            // builds used 4.2M tokens): a third now would most likely too. The round ends and
            // the next starts by itself days later (`ROUND_WAIT_DAYS`).
            let reason = format!(
                "{STALLED_FAILURE} ({})",
                courier.last_failure.as_deref().unwrap_or("no reason given")
            );
            give_up(pool, courier.id, Some(&reason), true).await?;
            continue;
        }
        if courier.waiting {
            continue;
        }
        let mut hosts = courier.hosts.clone();
        if let Some(host) = courier.tracking_url.as_deref().and_then(host_of)
            && !hosts.contains(&host)
        {
            hosts.insert(0, host);
        }
        hosts.retain(|h| valid_host(h));
        hosts.truncate(5);
        if hosts.is_empty() || !valid_name(&courier.name) || !valid_code(&courier.code) {
            give_up(
                pool,
                courier.id,
                Some("the courier has no usable tracking address, name or code"),
                false,
            )
            .await?;
            continue;
        }
        let notes = courier
            .notes
            .filter(|n| !n.trim().is_empty())
            .or_else(|| {
                courier
                    .tracking_url
                    .as_ref()
                    .map(|u| format!("Tracked at {u}"))
            })
            .unwrap_or_default();
        let spec = NewProvider {
            code: courier.code.clone(),
            name: courier.name.trim().to_string(),
            method: courier.method,
            needs_credential: courier.requires_credential,
            notes,
            sample: courier.sample,
            // Only the first host's own domain. A further host elsewhere (an API a platform
            // admin approved) is one more exact host; the domain stays, so the page's key
            // endpoint on another subdomain stays reachable (the scaffold then writes no
            // domain line for the deploy gate, which would refuse the outside host).
            domain: courier
                .domain
                .filter(|d| super::psl::registrable(&hosts[0]).as_deref() == Some(d.as_str())),
            verify_site: courier.verify_site,
            site_trusted: courier.site_trusted && !courier.verify_site,
            hosts,
            tracking_url: courier.tracking_url,
            login: courier.login,
            credential_mode: Some(courier.credential_mode),
            doc_hosts: courier.doc_hosts,
            has_link: courier.has_link,
            review_notes: courier.review_notes.filter(|n| !n.trim().is_empty()),
        };
        match repairs::open_as(
            pool,
            "new_provider",
            &spec.code,
            None,
            json!(spec),
            "engine",
        )
        .await
        {
            Ok(_) => opened += 1,
            // Another Engine instance was quicker.
            Err(RequestError::AlreadyOpen) => {}
            Err(RequestError::Database(error)) => return Err(error),
            Err(RequestError::Invalid(_)) => {}
        }
    }
    Ok(opened)
}

#[derive(sqlx::FromRow)]
struct Searching {
    id: Uuid,
    code: String,
    name: String,
    rejected: Vec<String>,
    failed: i64,
    last_failure: Option<String>,
    waiting: bool,
}

/// Opens a discovery task for every courier whose site is searched for and that has no task
/// open; a courier inserted by hand with its name only (building, no address, no hosts) is
/// searched for too. A failed search counts as a failed try: after `MAX_BUILD_TRIES` in this
/// round the courier is marked failed.
async fn open_discovery_tasks(pool: &PgPool) -> Result<(), sqlx::Error> {
    // A courier inserted by hand with an empty address ('' or spaces) has no address: it is
    // searched for like one without (Phase 8.6.2), instead of a build that cannot start.
    sqlx::query(
        "UPDATE providers SET tracking_url = NULL, updated_at = now()
          WHERE status = 'building' AND btrim(tracking_url) = ''",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE providers SET discovery = 'searching', updated_at = now()
          WHERE status = 'building' AND discovery IS NULL AND tracking_url IS NULL
            AND cardinality(hosts) = 0",
    )
    .execute(pool)
    .await?;
    let due = sqlx::query_as::<_, Searching>(concat!(
        "SELECT p.id, p.code, p.name, p.discovery_rejected AS rejected,
                (SELECT count(*) FROM repair_tasks t
                  WHERE t.adapter_key = p.code AND t.kind = 'discover' AND t.status = 'failed'
                    AND NOT t.no_online_tracking
                    -- A search that could not reach the internet is no failed try (2026-12-09).
                    AND t.failure_reason IS DISTINCT FROM '",
        crate::network_unreachable_failure!(),
        "'
                    AND t.created_at >= COALESCE(p.build_started_at, p.created_at)) AS failed,
                (SELECT t.failure_reason FROM repair_tasks t
                  WHERE t.adapter_key = p.code AND t.kind = 'discover' AND t.status = 'failed'
                  ORDER BY t.finished_at DESC NULLS LAST LIMIT 1) AS last_failure,
                EXISTS (SELECT 1 FROM repair_tasks t
                         WHERE t.adapter_key = p.code AND t.kind = 'discover'
                           AND t.status = 'failed'
                           AND t.created_at >= COALESCE(p.build_started_at, p.created_at)
                           AND ",
        crate::next_try_at!("t", "$1"),
        " > now()) AS waiting
           FROM providers p
          WHERE p.status = 'building' AND p.enabled AND p.discovery = 'searching'
            AND NOT EXISTS (SELECT 1 FROM repair_tasks t
                             WHERE t.adapter_key = p.code AND t.status IN ('pending', 'running'))"
    ))
    .bind(RETRY_AFTER_MINUTES)
    .fetch_all(pool)
    .await?;
    for courier in due {
        if courier.failed >= MAX_BUILD_TRIES {
            let reason = format!(
                "the courier's site could not be found ({}); add the courier with its tracking \
                 address, or start the search again (admin retry-provider)",
                courier.last_failure.as_deref().unwrap_or("no reason given")
            );
            give_up(pool, courier.id, Some(&reason), true).await?;
            continue;
        }
        if courier.waiting {
            continue;
        }
        if !searchable_name(&courier.name) {
            give_up(
                pool,
                courier.id,
                Some(
                    "the courier's name has no Latin letters or digits to search for; add it \
                     with its tracking address",
                ),
                false,
            )
            .await?;
            continue;
        }
        if !valid_name(&courier.name) || !valid_code(&courier.code) {
            give_up(
                pool,
                courier.id,
                Some("the courier has no usable name or code"),
                false,
            )
            .await?;
            continue;
        }
        let request = json!({
            "code": courier.code,
            "name": courier.name.trim(),
            "rejected_hosts": courier.rejected,
        });
        match repairs::open_as(pool, "discover", &courier.code, None, request, "engine").await {
            Ok(_) | Err(RequestError::AlreadyOpen) | Err(RequestError::Invalid(_)) => {}
            Err(RequestError::Database(error)) => return Err(error),
        }
    }
    Ok(())
}

/// Ends a build round that could not be finished. `retryable`: a round that may go better
/// another day starts again by itself after `ROUND_WAIT_DAYS` (Phase 7.4); a courier with no
/// usable name or address, say, never does. A re-check round of a courier with no online
/// tracking that fails for any reason goes back to "no online tracking" (Phase 7.1), never to
/// 'failed': nothing changed for its users.
async fn give_up(
    pool: &PgPool,
    id: Uuid,
    reason: Option<&str>,
    retryable: bool,
) -> Result<(), sqlx::Error> {
    let mut conn = pool.acquire().await?;
    give_up_in(&mut conn, id, reason, retryable).await
}

/// [`give_up`] in the caller's transaction.
pub(crate) async fn give_up_in(
    conn: &mut PgConnection,
    id: Uuid,
    reason: Option<&str>,
    retryable: bool,
) -> Result<(), sqlx::Error> {
    let reason = reason.unwrap_or("the AI could not build an adapter");
    let rechecked: Option<bool> = sqlx::query_scalar(
        "UPDATE providers SET
                status = CASE WHEN no_tracking_since IS NOT NULL THEN 'no_online_tracking'
                              ELSE 'failed' END,
                build_failure = CASE WHEN no_tracking_since IS NOT NULL THEN NULL ELSE $2 END,
                no_tracking_reason = CASE WHEN no_tracking_since IS NOT NULL
                                          THEN COALESCE(no_tracking_reason, $6)
                                          ELSE no_tracking_reason END,
                recheck_at = CASE WHEN no_tracking_since IS NOT NULL
                                  THEN now() + make_interval(days => $4) ELSE recheck_at END,
                next_round_at = CASE WHEN no_tracking_since IS NULL AND $3 AND build_round <= 3
                                     THEN now() + make_interval(days => ($5::int[])[build_round])
                                END,
                updated_at = now()
          WHERE id = $1 AND status = 'building'
         RETURNING no_tracking_since IS NOT NULL",
    )
    .bind(id)
    .bind(reason.chars().take(2000).collect::<String>())
    .bind(retryable)
    .bind(recheck_days())
    .bind(ROUND_WAIT_DAYS.to_vec())
    .bind(ADMIN_NO_TRACKING)
    .fetch_optional(&mut *conn)
    .await?;
    if rechecked.is_some() {
        // The courier failed, or went back to "no online tracking": an early first result
        // read while its site was explored is not kept (2026-12-09).
        sqlx::query(
            "DELETE FROM tracking_events e USING shipments s
              WHERE e.shipment_id = s.id AND s.provider_id = $1 AND e.source = 'early'",
        )
        .bind(id)
        .execute(&mut *conn)
        .await?;
    }
    match rechecked {
        Some(true) => tracing::info!(provider_id = %id,
            "the re-check found no tracking again; looked at again later"),
        Some(false) => tracing::warn!(provider_id = %id, retryable,
            "no adapter could be built; the courier is marked failed"),
        None => {}
    }
    Ok(())
}

/// Some request waits on the courier `p` (D7): rounds and re-checks spend AI tokens, so they
/// start only for a courier somebody is waiting for.
macro_rules! somebody_waits {
    () => {
        "EXISTS (SELECT 1 FROM tracking_requests r JOIN shipments s ON s.id = r.shipment_id
                  WHERE s.provider_id = p.id AND r.status = 'active' AND s.archived_at IS NULL)"
    };
}

/// A new-adapter task of courier `p` was merged, and its adapter never registered: building it
/// again would make a second adapter for the same courier (check-review1 B15).
macro_rules! merged_not_deployed {
    () => {
        "(EXISTS (SELECT 1 FROM repair_tasks t
                   WHERE t.adapter_key = p.code AND t.kind = 'new_provider'
                     AND t.status = 'published' AND t.merged_at IS NOT NULL)
          AND NOT EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = p.id))"
    };
}

/// Starts the re-check of every courier with no online tracking whose time came, while
/// somebody waits on it (D7; otherwise it starts as soon as a request arrives). Its site is
/// searched for again when it has none. The reason, who said it and since when are kept: they
/// mark the round as a re-check, which goes back to "no online tracking" if it fails.
async fn start_rechecks(pool: &PgPool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let started: Vec<Uuid> = sqlx::query_scalar(concat!(
        "UPDATE providers p SET status = 'building', build_started_at = now(), build_round = 1,
                updated_at = now(), recheck_at = NULL, next_round_at = NULL,
                discovery = CASE WHEN p.tracking_url IS NULL AND cardinality(p.hosts) = 0
                                 THEN 'searching' ELSE p.discovery END,
                discovered_url = CASE WHEN p.tracking_url IS NULL AND cardinality(p.hosts) = 0
                                      THEN NULL ELSE p.discovered_url END
          WHERE p.status = 'no_online_tracking' AND p.enabled AND p.recheck_at <= now()
            AND NOT ",
        merged_not_deployed!(),
        " AND ",
        somebody_waits!(),
        " RETURNING p.id"
    ))
    .fetch_all(&mut *tx)
    .await?;
    for id in &started {
        requeue_waiting(&mut tx, *id).await?;
        tracing::info!(provider_id = %id, "a courier with no online tracking is looked at again");
    }
    tx.commit().await
}

/// Starts the next round of every failed build whose wait is over (Phase 7.4), while somebody
/// waits on it. Never a courier waiting for a login (storing one restarts it), nor one whose
/// adapter was merged and waits to be deployed.
async fn start_due_rounds(pool: &PgPool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let started: Vec<Uuid> = sqlx::query_scalar(concat!(
        "UPDATE providers p SET status = 'building', build_round = p.build_round + 1,
                build_started_at = now(), next_round_at = NULL, build_failure = NULL,
                updated_at = now(),
                discovery = CASE WHEN p.discovery IN ('searching', 'waiting')
                                 THEN 'searching' ELSE p.discovery END,
                discovered_url = CASE WHEN p.discovery IN ('searching', 'waiting')
                                      THEN NULL ELSE p.discovered_url END,
                discovery_evidence = CASE WHEN p.discovery IN ('searching', 'waiting')
                                          THEN NULL ELSE p.discovery_evidence END
          WHERE p.status = 'failed' AND p.enabled AND NOT p.waiting_for_login
            AND p.next_round_at <= now() AND p.build_round < 100
            AND NOT ",
        merged_not_deployed!(),
        " AND ",
        somebody_waits!(),
        " RETURNING p.id"
    ))
    .fetch_all(&mut *tx)
    .await?;
    for id in &started {
        requeue_waiting(&mut tx, *id).await?;
        tracing::info!(provider_id = %id, "a failed build starts its next round by itself");
    }
    tx.commit().await
}

/// A courier marked live without any adapter (a row inserted by hand: the status defaults to
/// 'live', migrations/0020) that somebody waits on is built (Phase 7.5). A courier whose
/// adapter is only switched off has its adapter: it is not built again.
async fn start_live_without_adapter(pool: &PgPool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let started: Vec<Uuid> = sqlx::query_scalar(concat!(
        "UPDATE providers p SET status = 'building', build_started_at = now(), build_round = 1,
                next_round_at = NULL, updated_at = now(),
                tracking_url = NULLIF(btrim(p.tracking_url), ''),
                discovery = CASE WHEN NULLIF(btrim(p.tracking_url), '') IS NULL
                                      AND cardinality(p.hosts) = 0
                                 THEN 'searching' ELSE p.discovery END
          WHERE p.status = 'live' AND p.enabled
            AND NOT EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = p.id)
            AND ",
        somebody_waits!(),
        " RETURNING p.id"
    ))
    .fetch_all(&mut *tx)
    .await?;
    for id in &started {
        requeue_waiting(&mut tx, *id).await?;
        tracing::warn!(provider_id = %id, "a live courier without an adapter is built");
    }
    tx.commit().await
}

/// A live courier with no adapter at all that a request names: built now (Phase 7.5), in the
/// request's transaction. Returns whether it was. The caller keeps the request waiting.
pub(crate) async fn build_live_without_adapter(
    conn: &mut PgConnection,
    provider_id: Uuid,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE providers p SET status = 'building', build_started_at = now(), build_round = 1,
                next_round_at = NULL, updated_at = now(),
                tracking_url = NULLIF(btrim(p.tracking_url), ''),
                discovery = CASE WHEN NULLIF(btrim(p.tracking_url), '') IS NULL
                                      AND cardinality(p.hosts) = 0
                                 THEN 'searching' ELSE p.discovery END
          WHERE p.id = $1 AND p.status = 'live'
            AND NOT EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = p.id)",
    )
    .bind(provider_id)
    .execute(conn)
    .await?
    .rows_affected()
        > 0)
}

/// Who says a courier has no online tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoTrackingBy {
    /// The search for its site: no own site, or one without tracking.
    Discovery,
    /// The AI agent, having looked at its site, while building a new courier.
    Agent,
    /// A platform admin.
    Admin,
}

impl NoTrackingBy {
    fn as_str(self) -> &'static str {
        match self {
            NoTrackingBy::Discovery => "discovery",
            NoTrackingBy::Agent => "agent",
            NoTrackingBy::Admin => "admin",
        }
    }
}

/// Marks a courier being built as having no online tracking (Phase 7.1): its requests are
/// answered plainly and kept, nothing is built, and it is looked at again after
/// `recheck_days()`. Never a courier that has an adapter (a live one cannot lose its tracking
/// by anybody's word). Returns whether it was marked.
pub(crate) async fn mark_no_tracking(
    conn: &mut PgConnection,
    code: &str,
    reason: &str,
    by: NoTrackingBy,
) -> Result<bool, sqlx::Error> {
    let marked = sqlx::query(
        "UPDATE providers SET status = 'no_online_tracking', no_tracking_reason = left($2, 500),
                no_tracking_by = $3, no_tracking_since = COALESCE(no_tracking_since, now()),
                recheck_at = now() + make_interval(days => $4), next_round_at = NULL,
                build_failure = NULL, updated_at = now()
          WHERE code = $1 AND status = 'building'
            AND NOT EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = providers.id)",
    )
    .bind(code)
    .bind(reason)
    .bind(by.as_str())
    .bind(recheck_days())
    .execute(&mut *conn)
    .await?
    .rows_affected()
        > 0;
    if marked {
        tracing::warn!(courier = %code, by = by.as_str(), "the courier has no online tracking");
    }
    Ok(marked)
}

/// What a platform admin's "no online tracking" did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminMarked {
    Marked,
    /// No courier with this code.
    Unknown,
    /// The courier has an adapter (switched off or not): it must be switched off by other
    /// means; its tracking is never taken away by this.
    HasAdapter,
}

/// A platform admin says a courier has no online tracking (Phase 7.1): from 'building' (any
/// open task of it ends), 'failed', or 'no_online_tracking' (the reason is updated). Audited.
pub async fn mark_no_tracking_by_admin(
    pool: &PgPool,
    code: &str,
    reason: Option<&str>,
    admin: Option<Uuid>,
) -> Result<AdminMarked, sqlx::Error> {
    let reason = reason
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or(ADMIN_NO_TRACKING);
    let mut tx = pool.begin().await?;
    let found: Option<(Uuid, String, bool)> = sqlx::query_as(
        "SELECT p.id, p.status, EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = p.id)
           FROM providers p WHERE p.code = $1 FOR UPDATE",
    )
    .bind(code)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((provider_id, status, has_adapter)) = found else {
        return Ok(AdminMarked::Unknown);
    };
    if has_adapter || status == "live" {
        return Ok(AdminMarked::HasAdapter);
    }
    if status == "building" {
        sqlx::query(
            "UPDATE repair_tasks SET status = 'failed', failure_reason = $2, finished_at = now(),
                                     updated_at = now(), claim_token = NULL
              WHERE adapter_key = $1 AND status IN ('pending', 'running')",
        )
        .bind(code)
        .bind(ENDED_BY_NO_TRACKING)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "UPDATE providers SET status = 'no_online_tracking', no_tracking_reason = left($2, 500),
                no_tracking_by = 'admin', no_tracking_since = COALESCE(no_tracking_since, now()),
                recheck_at = now() + make_interval(days => $3), next_round_at = NULL,
                build_failure = NULL, waiting_for_login = false, needs_login_since = NULL,
                pending_host = NULL, pending_host_source = NULL, updated_at = now()
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(reason)
    .bind(recheck_days())
    .execute(&mut *tx)
    .await?;
    audit(
        &mut tx,
        Audit {
            actor_type: "admin",
            actor_id: admin.map(|id| id.to_string()),
            action: "provider.no_tracking",
            allowed: true,
            provider_id: Some(provider_id),
            details: Some(json!({ "code": code, "was": status })),
            ..Audit::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(AdminMarked::Marked)
}

/// A user's link for a courier that has a site already (Phase 6, M6): when its host is
/// outside the courier's domain, hosts and read-only hosts, it waits for one platform admin's
/// approval (`pending_host`, from `user_link`), who may let the AI read it once as plain text.
/// The build is not held up by it. A host that is no acceptable outside host is ignored; a
/// courier with another host waiting keeps that one. Returns whether the host now waits.
pub async fn note_user_link(pool: &PgPool, code: &str, link: &str) -> Result<bool, sqlx::Error> {
    let Some(host) = host_of(link) else {
        return Ok(false);
    };
    if !repairs::acceptable_outside_host(&host) {
        return Ok(false);
    }
    let mut tx = pool.begin().await?;
    let noted = sqlx::query(
        "UPDATE providers SET pending_host = $2, pending_host_source = 'user_link',
                              updated_at = now()
          WHERE code = $1 AND enabled AND pending_host IS NULL
            AND (tracking_url IS NOT NULL OR cardinality(hosts) > 0)
            AND NOT ($2 = ANY(hosts)) AND NOT ($2 = ANY(doc_hosts))
            AND (tracking_url IS NULL OR tracking_url NOT LIKE 'http%://' || $2 || '/%')
            AND (domain IS NULL OR NOT ($2 = domain OR $2 LIKE '%.' || domain))",
    )
    .bind(code)
    .bind(&host)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if noted {
        sqlx::query(
            "SELECT raise_alert('needs_person', $1,
                                jsonb_build_object('reason', 'host_waiting', 'host', $2::text),
                                'host_waiting:' || $1 || ':' || $2)",
        )
        .bind(code)
        .bind(&host)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(noted)
}

/// What an admin's retry did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retried {
    /// Building again (a failed courier), or looked at again (one with no online tracking).
    Started,
    /// No failed courier, nor one with no online tracking, has this code.
    NotFailed,
    /// Its adapter was merged and waits to be deployed: a new build would make a second
    /// adapter for the same courier (check-review1 B15). Nothing changed.
    MergedNotDeployed,
}

/// What an admin is told about `Retried::MergedNotDeployed`.
pub const MERGED_NOT_DEPLOYED: &str = "its adapter was merged and waits to be deployed: check \
     that the automatic update runs (systemctl --user status courier-auto-update)";

/// Puts a failed courier back to 'building' for a new round of tries, or looks at a courier
/// with no online tracking again at once, and lets its waiting requests wait again. Automatic
/// rounds count from 1 again. A courier whose build of this round was a dry run (it is not
/// built again by itself, 2026-12-09) gets a new round too.
pub async fn retry_provider(pool: &PgPool, code: &str) -> Result<Retried, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let found: Option<(Uuid, String, bool, bool)> = sqlx::query_as(concat!(
        "SELECT p.id, p.status, ",
        merged_not_deployed!(),
        ", EXISTS (SELECT 1 FROM repair_tasks t
                    WHERE t.adapter_key = p.code AND t.kind = 'new_provider'
                      AND t.status = 'failed' AND t.dry_run
                      AND t.created_at >= COALESCE(p.build_started_at, p.created_at))
           AND NOT EXISTS (SELECT 1 FROM repair_tasks t
                            WHERE t.adapter_key = p.code AND t.status IN ('pending', 'running'))
           FROM providers p WHERE p.code = $1 FOR UPDATE"
    ))
    .bind(code)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, status, merged, dry_run_done)) = found else {
        return Ok(Retried::NotFailed);
    };
    let built_dry = status == "building" && dry_run_done;
    if !matches!(status.as_str(), "failed" | "no_online_tracking") && !built_dry {
        return Ok(Retried::NotFailed);
    }
    if merged {
        return Ok(Retried::MergedNotDeployed);
    }
    if status == "no_online_tracking" {
        sqlx::query(
            "UPDATE providers p SET status = 'building', build_started_at = now(),
                    build_round = 1, updated_at = now(), recheck_at = NULL, next_round_at = NULL,
                    discovery = CASE WHEN p.tracking_url IS NULL AND cardinality(p.hosts) = 0
                                     THEN 'searching' ELSE p.discovery END,
                    discovered_url = CASE WHEN p.tracking_url IS NULL
                                               AND cardinality(p.hosts) = 0
                                          THEN NULL ELSE p.discovered_url END
              WHERE p.id = $1",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "UPDATE providers SET status = 'building', build_failure = NULL,
                                  build_started_at = now(), build_round = 1, next_round_at = NULL,
                                  waiting_for_login = false, updated_at = now(),
                                  needs_login_since = NULL,
                                  -- An admin's retry may be reviewed and rebuilt once again,
                                  -- without the last review's notes (Phase 9, 0b).
                                  review_rebuilds = 0, review_notes = NULL,
                                  -- A courier whose site was not approved is searched for again.
                                  discovery = CASE WHEN discovery IN ('searching', 'waiting')
                                                   THEN 'searching' ELSE discovery END,
                                  discovered_url = CASE WHEN discovery IN ('searching', 'waiting')
                                                        THEN NULL ELSE discovered_url END,
                                  discovery_evidence = CASE WHEN discovery IN ('searching', 'waiting')
                                                            THEN NULL ELSE discovery_evidence END,
                                  -- Rejected hosts stay rejected: a look-alike an admin turned
                                  -- down is never proposed again (each round allows
                                  -- discovery::MAX_REJECTIONS more rejections).
                                  discovery_rejected = discovery_rejected
              WHERE id = $1",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    requeue_waiting(&mut tx, id).await?;
    tx.commit().await?;
    open_build_tasks(pool).await?;
    Ok(Retried::Started)
}

/// `retry_provider`, answering only whether it started.
pub async fn retry(pool: &PgPool, code: &str) -> Result<bool, sqlx::Error> {
    Ok(retry_provider(pool, code).await? == Retried::Started)
}

/// A courier whose build stopped because the courier refused its login is built again once a
/// new login is stored: back to 'building' with a fresh round of tries. Returns whether it was
/// waiting. The caller opens the build task after its transaction commits
/// (`open_build_tasks`).
pub(crate) async fn resume_after_login(
    conn: &mut PgConnection,
    provider_id: Uuid,
    organization: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    // Only a login the build may use (`credentials::login_for_repair`): the platform's, or the
    // adding organization's. Another organization's login restarted the build, which then
    // failed again without a login it may use (bug fixes 4c1).
    let resumed = sqlx::query(
        "UPDATE providers SET status = 'building', waiting_for_login = false, build_failure = NULL,
                              build_started_at = now(), updated_at = now(),
                              needs_login_since = NULL
          WHERE id = $1 AND waiting_for_login AND status = 'failed'
            AND ($2::uuid IS NULL OR added_by_organization = $2)",
    )
    .bind(provider_id)
    .bind(organization)
    .execute(&mut *conn)
    .await?
    .rows_affected()
        > 0;
    if resumed {
        requeue_waiting(conn, provider_id).await?;
        tracing::info!(%provider_id, "a new login was stored; the adapter is built again");
    }
    Ok(resumed)
}

/// Shipments with a subscriber whose lookup never started are looked at again soon.
async fn requeue_waiting(conn: &mut PgConnection, provider_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE shipments s SET next_poll_at = clock_timestamp() + interval '60 seconds'
          WHERE s.provider_id = $1 AND s.archived_at IS NULL AND s.next_poll_at IS NULL
            AND EXISTS (SELECT 1 FROM tracking_requests r
                         WHERE r.shipment_id = s.id AND r.status = 'active')",
    )
    .bind(provider_id)
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{host_of, public_host, valid_name};

    #[test]
    fn a_name_that_resolves_to_the_address_in_it_is_not_public() {
        // Bug fixes 4c4 (L10).
        for host in [
            "127.0.0.1.nip.io",
            "app.10.0.0.1.nip.io",
            "app-169-254-169-254.sslip.io",
            "10-0-0-1.example.com",
            "x.192.168.1.1.example.com",
            "anything.nip.io",
            "nip.io",
            "foo.localtest.me",
            "lvh.me",
            "a.traefik.me",
        ] {
            assert!(!public_host(host), "{host}");
        }
        for host in [
            "track.bluedart.com",
            "api.delhivery.com",
            "www.dtdc.in",
            "shiprocket.co",
            "v1.2.api.example.com",
            "web-2024-01.example.com",
            "1.2.3.example.com",
            "notnip.io",
            "status-10-20-30.example.com",
        ] {
            assert!(public_host(host), "{host}");
        }
    }

    #[test]
    fn a_name_with_a_line_break_or_an_odd_character_is_refused() {
        for name in [
            "Gate\u{2028}  pwn:",
            "Gate\u{2029}x",
            "Gate\u{a0}Test",
            "Gate\tTest",
            "Gate\u{3000}Test",
            "Gate\u{85}x",
            "Gate\u{0}x",
            "Gate\u{200b}x",
            "Gate\u{202e}x",
            "Gate\u{e000}x",
            "Gate\nTest",
            "Gate's",
            "",
        ] {
            assert!(!valid_name(name), "{name:?}");
        }
        for name in [
            "Gate Test",
            "டெலிவரி Express",
            "DHL (India) - 2",
            " Padded ",
            &"\u{b9f}".repeat(100),
            "\u{d38}\u{d4d}\u{200c}\u{d2a}\u{d40}\u{d21}\u{d4d}",
        ] {
            assert!(valid_name(name), "{name:?}");
        }
    }

    #[test]
    fn an_address_with_a_user_part_or_an_odd_character_has_no_host() {
        for url in [
            "http://c.example@169.254.169.254:80@c.example/",
            "https://c.example@evil.example/",
            "https://c.example\\@evil.example/",
            "https://c.example:/x",
            "https://c.example:80a/x",
            "https://c.example:123456/x",
            "https://c.example:0/x",
            "https://c.example:99999/x",
            "HTTPS://c.example/x",
            "https://c.example:000080/x",
            "https://c.example/\\x",
            "https://c.example /x",
            "https://c.example/\u{e9}",
            "https://c.example/\tx",
            "ftp://c.example/",
        ] {
            assert_eq!(host_of(url), None, "{url}");
        }
        assert_eq!(
            host_of("https://C.Example:8443/t?e=a@b.example").as_deref(),
            Some("c.example")
        );
        assert_eq!(host_of("http://c.example").as_deref(), Some("c.example"));
    }
}

#[cfg(test)]
mod reserved {
    use crate::services::repairs::RESERVED_CODES;

    #[test]
    fn every_shared_adapter_module_is_a_reserved_code() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../courier-adapters/adapters");
        let mut modules: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter_map(|name| name.strip_suffix(".py").map(str::to_string))
            .filter(|name| name != "__init__")
            .collect();
        modules.sort();
        assert_eq!(modules, RESERVED_CODES);
        assert_eq!(super::code_from_name("India"), None);
    }
}
