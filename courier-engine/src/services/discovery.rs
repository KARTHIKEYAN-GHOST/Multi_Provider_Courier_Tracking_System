//! A courier added by its name only gets its tracking site found and approved by proof, with
//! nobody asked (Phase 9, item 0; it replaces the admin's approval of Phase 1 and the Wikidata
//! rule of Phase 4).
//!
//! 1. A courier added without a tracking address is 'building' with `discovery = 'searching'`
//!    ([`super::onboarding::add_courier`]; a row inserted by hand with only a name too).
//! 2. [`super::onboarding::open_build_tasks`] opens a task of kind `discover` for it. The repair
//!    service looks the courier up on Wikidata, tries domains made from its name, and searches
//!    the web (a keyless search, and Tavily when a key is set). It reports up to
//!    [`MAX_CANDIDATES`] ranked candidates ([`found`]).
//! 3. Every candidate is checked again here from its address alone ([`static_problem`]): no IP
//!    address or punycode name, no public suffix, shared hosting or paste site, the courier's
//!    name in the domain, and not within two edits of another live courier's domain. What the
//!    service wrote about a page never loosens these rules.
//! 4. The first candidate that passes becomes the courier's site at once
//!    (`site_approved_by = 'auto'`) and its adapter is built. The build is the proof: a made-up
//!    number must be "not found" (asked first and last) and the requester's own number must
//!    give events (`repairs::finish`). A failed proof moves to the next candidate
//!    ([`next_candidate`]) without counting a try; when none is left the courier fails and
//!    tries again by itself later (Phase 7.4 rounds).
//! 5. A requester's login is sent to the chosen site only once the build proved it with a
//!    public lookup of a requester's own number ([`site_trusted!`](crate::services)). Being
//!    "secret-safe" (strong name match, the name on the page, a form, no bot wall) is only a
//!    hint: every signal of it can be faked by whoever runs the site (review of Phase 9).
//! 6. A link a requester gives is only a hint ([`take_user_link`]): the site is still searched
//!    for, and the link only puts first a found candidate of its domain that an independent
//!    source names too.
//!
//! A platform admin can still approve a site ([`approve`], perhaps with an address of their
//! own) or reject one ([`reject`]): overrides, never a step of the normal flow.

use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use unicode_normalization::UnicodeNormalization;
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
/// The most candidates one report may carry, and their evidence together.
pub const MAX_CANDIDATES: usize = 5;
pub const MAX_TOTAL_EVIDENCE_BYTES: usize = 48 * 1024;

/// Why a courier failed when no candidate site could be confirmed. Not final: the courier
/// tries again by itself after 1, 3 and 7 days while somebody waits (Phase 7.4).
pub const SITE_NOT_FOUND_FAILURE: &str = "no website of this courier could be confirmed";
/// Why a courier failed whose only way in is a login while its site was not confirmed well
/// enough to receive one (Phase 9, P2). Nobody is asked: the login is never sent.
pub const SITE_NOT_TRUSTED_FAILURE: &str =
    "its website could not be confirmed well enough to send a login to it";

/// Whether `host` was rejected for a courier: the same host, or another host of the same
/// registrable domain (Phase 8.6.1). After www.x.com was rejected, shop.x.com is the same
/// site under another name and is refused too.
fn is_rejected(rejected: &[String], host: &str) -> bool {
    let domain = psl::registrable(host);
    rejected
        .iter()
        .any(|h| h == host || (domain.is_some() && psl::registrable(h) == domain))
}

/// What a courier marked failed after its found sites were rejected shows.
pub const REJECTED_FAILURE: &str = "every site the search found for this courier was rejected; \
     add the courier with its tracking address, or start the search again (admin retry-provider)";

#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("{0}")]
    Invalid(&'static str),
    /// No courier with this code has a site an admin could approve or reject.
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

/// What became of the candidates the repair service found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// A candidate passed the checks and is the courier's site now; its adapter is built,
    /// which proves it.
    Chosen,
    /// No candidate passed the checks: the courier fails for now and tries again by itself
    /// later (a wrong set of candidates is no verdict on the courier).
    NoneUsable,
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

// ----------------------------------------------------------------------------- the name rule

/// Words of a courier's name that say nothing about which courier it is. The repair service
/// has the same lists (`discover.py`: `_FILLER` and `_GENERIC`); both sides must agree, and the
/// tests share sample pairs.
const FILLER_WORDS: [&str; 23] = [
    "the",
    "and",
    "of",
    "courier",
    "couriers",
    "express",
    "logistics",
    "ltd",
    "limited",
    "pvt",
    "private",
    "inc",
    "co",
    "company",
    "services",
    "service",
    "india",
    "parcel",
    "parcels",
    "llp",
    "corp",
    "corporation",
    "plc",
];

/// The legal-form words of a company's name ("North Superfast Service Limited"): taken off
/// before the name's words are run together, so `northsuperfastservice.com` is exactly the
/// name (2026-12-09). The repair service has the same set (`discover.py`: `_LEGAL`); the
/// intake's name matching drops them too (`intake::normalise`).
pub const LEGAL_WORDS: [&str; 11] = [
    "limited",
    "ltd",
    "pvt",
    "private",
    "llp",
    "inc",
    "co",
    "company",
    "corp",
    "corporation",
    "plc",
];

/// Words that tell no courier apart: a domain holding only these of a name is not the
/// courier's ("Azeem Transport" is not besttransport.com). A superset of [`FILLER_WORDS`].
pub const GENERIC_WORDS: [&str; 49] = [
    "transport",
    "transports",
    "transporter",
    "transporters",
    "logistic",
    "logistics",
    "cargo",
    "cargos",
    "express",
    "courier",
    "couriers",
    "carrier",
    "carriers",
    "freight",
    "roadways",
    "roadlines",
    "roadline",
    "movers",
    "packers",
    "shipping",
    "travels",
    "lines",
    "parcel",
    "parcels",
    "delivery",
    "services",
    "service",
    "company",
    "agency",
    "agencies",
    "enterprises",
    "trading",
    "global",
    "international",
    "india",
    "group",
    "the",
    "and",
    "of",
    "co",
    "ltd",
    "limited",
    "pvt",
    "private",
    "inc",
    "llp",
    "corp",
    "corporation",
    "plc",
];

/// The ASCII words of a name: accents folded away (NFKD, then only ASCII kept), lower case,
/// runs of letters and digits.
fn ascii_words(name: &str) -> Vec<String> {
    let folded: String = name
        .nfkd()
        .filter(char::is_ascii)
        .collect::<String>()
        .to_ascii_lowercase();
    folded
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The words of a name that tell it apart (fillers dropped, unless that leaves nothing).
fn name_words(name: &str) -> Vec<String> {
    let words = ascii_words(name);
    let telling: Vec<String> = words
        .iter()
        .filter(|w| !FILLER_WORDS.contains(&w.as_str()) && w.len() >= 2)
        .cloned()
        .collect();
    if telling.is_empty() { words } else { telling }
}

/// The parts of a name the domain is compared with: its telling words run together, all its
/// words run together, and its distinctive words (no generic word, three letters or more).
fn name_parts(name: &str) -> (String, String, Vec<String>) {
    let telling = name_words(name);
    let compact = telling.concat();
    // Every word but the legal form's (unless that leaves nothing): "North Superfast Service
    // Limited" is `northsuperfastservice`.
    let words = ascii_words(name);
    let legal_free: Vec<&String> = words
        .iter()
        .filter(|w| !LEGAL_WORDS.contains(&w.as_str()))
        .collect();
    let full = if legal_free.is_empty() {
        words.concat()
    } else {
        legal_free.into_iter().map(String::as_str).collect()
    };
    let distinctive = telling
        .into_iter()
        .filter(|w| !GENERIC_WORDS.contains(&w.as_str()) && w.len() >= 3)
        .collect();
    (compact, full, distinctive)
}

/// The first label of a registrable domain, without dashes: what the name is looked for in.
fn bare_label(domain: &str) -> String {
    domain
        .split('.')
        .next()
        .unwrap_or_default()
        .replace('-', "")
}

/// Whether a registrable domain carries a courier's name: its compact name (three letters or
/// more) is in the domain's first label, or every distinctive word of it is, and it has at
/// least one. "Azeem Transport" is not besttransport.com; "Shree Maruti Courier" is not
/// maruti.com. The rule of the repair service's `discover.name_in_domain`.
pub fn name_in_domain(name: &str, domain: &str) -> bool {
    let (compact, full, distinctive) = name_parts(name);
    let bare = bare_label(domain);
    if compact.len() >= 3 && (bare == compact || bare == full || bare.contains(&compact)) {
        return true;
    }
    !distinctive.is_empty() && distinctive.iter().all(|w| bare.contains(w.as_str()))
}

/// Whether a domain's first label is exactly the courier's name (its compact name, all its
/// words, or its distinctive words run together): the strongest match an address can give.
fn domain_is_the_name(name: &str, domain: &str) -> bool {
    let (compact, full, distinctive) = name_parts(name);
    let bare = bare_label(domain);
    let joined = distinctive.concat();
    (compact.len() >= 3 && (bare == compact || bare == full))
        || (joined.len() >= 3 && bare == joined)
}

/// Why a candidate site cannot be a courier's own, judged from its address alone (never from
/// what the repair service wrote about the page), or None. `live`: the registrable domains of
/// the other live couriers.
pub fn static_problem(
    name: &str,
    host: &str,
    domain: Option<&str>,
    live: &[String],
) -> Option<&'static str> {
    let ip = host
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok();
    if ip || host.split('.').any(|label| label.starts_with("xn--")) {
        return Some("an address or a look-alike name");
    }
    let Some(domain) = domain.filter(|d| {
        psl::acceptable_domain(d) && !psl::on_denylist(d) && !psl::paste_or_file_host(host)
    }) else {
        return Some("shared hosting, a paste site or a public suffix");
    };
    if !name_in_domain(name, domain) {
        return Some("the domain does not carry the courier's name");
    }
    // 0 edits: another live courier's own domain (a franchise or a duplicate; a person
    // decides). 1-2: a look-alike (`skyklng.co` beside `skyking.co`).
    if live
        .iter()
        .any(|theirs| super::intake::damerau(theirs, domain) <= 2)
    {
        return Some("too close to another courier's domain");
    }
    None
}

/// Whether a chosen site passed the strong checks (Phase 9, 1.3): shown to the admins as a
/// hint only. No login is sent on it any more: each signal can be faked by whoever runs the
/// site or edits a public source (review of Phase 9), so a login waits for the proof.
fn secret_safe(name: &str, domain: &str, evidence: &Value) -> bool {
    let wikidata = evidence
        .get("sources")
        .and_then(Value::as_array)
        .is_some_and(|s| s.iter().any(|v| v == "wikidata"))
        && evidence
            .get("official_website")
            .and_then(Value::as_str)
            .and_then(|url| host_of(url.trim()))
            .and_then(|h| psl::registrable(&h))
            .as_deref()
            == Some(domain);
    let strong = wikidata || domain_is_the_name(name, domain);
    let on_page = evidence.get("name_on_page") == Some(&Value::Bool(true));
    let tracking = evidence
        .get("tracking_signals")
        .and_then(Value::as_array)
        .is_some_and(|s| !s.is_empty());
    let login_form = evidence.get("login_form") == Some(&Value::Bool(true));
    let bot_wall = !matches!(
        evidence.get("bot_wall"),
        None | Some(Value::Null) | Some(Value::Bool(false))
    );
    strong && on_page && (tracking || login_form) && !bot_wall
}

/// The sources a candidate came from, as the repair service names them (known words only).
fn sources_of(evidence: &Value) -> Vec<&'static str> {
    const KNOWN: [&str; 4] = ["wikidata", "guess", "keyless", "tavily"];
    let given = evidence.get("sources").and_then(Value::as_array);
    KNOWN
        .into_iter()
        .filter(|known| given.is_some_and(|s| s.iter().any(|v| v == known)))
        .collect()
}

/// The registrable domains of the live couriers other than `provider_id`.
async fn live_domains(
    conn: &mut PgConnection,
    provider_id: Uuid,
) -> Result<Vec<String>, sqlx::Error> {
    let live: Vec<(Option<String>, Vec<String>)> =
        sqlx::query_as("SELECT domain, hosts FROM providers WHERE status = 'live' AND id <> $1")
            .bind(provider_id)
            .fetch_all(&mut *conn)
            .await?;
    Ok(live
        .into_iter()
        .filter_map(|(domain, hosts)| {
            domain.or_else(|| hosts.first().and_then(|h| psl::registrable(h)))
        })
        .collect())
}

/// The readable part of a found address: search results and redirects can carry a query,
/// which would become part of the build's instructions. Only scheme, host and path are kept.
fn readable(url: &str) -> String {
    super::intake::split_url_keep_path(url)
        .map(|(plain, _)| plain)
        .unwrap_or_else(|| url.to_string())
}

/// Makes the candidate `candidate` (an entry of `site_candidates`) the courier's site, chosen
/// automatically and not proven yet. `new_round`: a courier being built starts a new round of
/// tries on it (after a failed proof, whose try is not counted).
async fn choose(
    conn: &mut PgConnection,
    provider_id: Uuid,
    candidate: &Value,
    new_round: bool,
) -> Result<(), sqlx::Error> {
    let url = candidate["url"].as_str().unwrap_or_default();
    let host = candidate["host"].as_str().unwrap_or_default();
    let safe = candidate["secret_safe"].as_bool().unwrap_or(false);
    sqlx::query(
        "UPDATE providers SET discovery = 'approved', discovered_url = $2, tracking_url = $2,
                              hosts = ARRAY[$3::text], domain = $4, site_approved_by = 'auto',
                              site_secret_safe = $5, site_proven_at = NULL,
                              discovery_decided_by = NULL, discovery_decided_at = now(),
                              build_started_at = CASE WHEN $6 THEN now() ELSE build_started_at END,
                              build_failure = NULL, updated_at = now()
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(url)
    .bind(host)
    .bind(psl::domain_for_host(host))
    .bind(safe)
    .bind(new_round)
    .execute(&mut *conn)
    .await?;
    // A login released for an earlier candidate goes back to being held: nobody's login
    // reaches a site the system chose before a public lookup proved it (`proven`). Secret-safe
    // is kept only as a ranking hint: every signal it rests on (a Wikidata claim anyone may
    // edit, a domain anyone may register, the page itself) can be faked by whoever runs the
    // site (review of Phase 9).
    super::credentials::hold_again(&mut *conn, provider_id).await?;
    Ok(())
}

/// A courier added with a requester's link (Phase 9). The link is only a hint, never the site
/// by itself (review of Phase 9): anyone can register a domain that carries a courier's name,
/// run it, and give their own number to prove it. The site is searched for by the name as for
/// any courier; the link only puts first a candidate of the same registrable domain that an
/// independent source also names (Wikidata, or a domain that is exactly the name), see
/// [`found`]. It must be an https address that passes [`static_problem`]; one that does not is
/// dropped. Returns whether it was kept as a hint.
pub(crate) async fn take_user_link(
    conn: &mut PgConnection,
    provider_id: Uuid,
    name: &str,
    link: &str,
) -> Result<bool, sqlx::Error> {
    // Only https: a login may follow the site once it is proven, never over cleartext.
    let checked = checked_url(link, true);
    let live = live_domains(conn, provider_id).await?;
    let problem = match &checked {
        Ok((_, host)) => static_problem(name, host, psl::registrable(host).as_deref(), &live)
            .map(|why| (host.clone(), why)),
        Err(_) => Some((
            host_of(link.trim()).unwrap_or_default(),
            "not a public https address",
        )),
    };
    if let Some((host, why)) = problem {
        sqlx::query(
            "UPDATE providers SET discovered_url = NULL,
                    discovery_evidence = jsonb_build_object('source', 'requester',
                        'dropped', jsonb_build_array(jsonb_build_object('host', $2::text,
                                                                        'why', $3::text)))
              WHERE id = $1",
        )
        .bind(provider_id)
        .bind(&host)
        .bind(why)
        .execute(&mut *conn)
        .await?;
        return Ok(false);
    }
    let (url, host) = checked.unwrap_or_default();
    sqlx::query(
        "UPDATE providers SET discovered_url = $2,
                discovery_evidence = jsonb_build_object('source', 'requester', 'hint', $3::text)
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(readable(&url))
    .bind(&host)
    .execute(&mut *conn)
    .await?;
    Ok(true)
}

/// Whether a found candidate confirms a requester's hint: the same registrable domain, named by
/// a source the requester does not control alone (Wikidata, or a domain that is exactly the
/// courier's name, which the search guessed).
fn confirms_hint(name: &str, candidate: &Value, hint_domain: &str) -> bool {
    let domain = candidate["domain"].as_str().unwrap_or_default();
    let from = |source: &str| {
        candidate["sources"]
            .as_array()
            .is_some_and(|s| s.iter().any(|v| v == source))
    };
    domain == hint_domain
        && (from("wikidata") || (from("guess") && domain_is_the_name(name, domain)))
}

/// The repair service found candidate sites for the courier of discovery task `task_id` (held
/// by `claim_token`): `(url, evidence)` pairs, best first. Ends the task ('done'). The first
/// candidate that passes [`static_problem`] becomes the courier's site and is built; when none
/// passes, the courier fails and tries again later by itself.
///
/// `single`: the one-site report of a service from before Phase 9. Its address must then be a
/// public https one not rejected before, or the report is refused (422) and the task stays
/// running, as it always was; in a list such a candidate is only dropped.
pub async fn found(
    pool: &PgPool,
    task_id: Uuid,
    claim_token: Uuid,
    candidates: &[(String, Value)],
    single: bool,
) -> Result<Found, DiscoveryError> {
    if single && let Some((url, _)) = candidates.first() {
        checked_url(url, true)?;
    }
    // What the service found is untrusted (it read search results and strangers' pages): only
    // a bounded number of candidates with bounded evidence is looked at.
    if candidates.is_empty() || candidates.len() > MAX_CANDIDATES {
        return Err(DiscoveryError::Invalid("candidates: 1 to 5 sites"));
    }
    let mut total = 0;
    for (_, evidence) in candidates {
        if !evidence.is_object() {
            return Err(DiscoveryError::Invalid("evidence: a JSON object"));
        }
        let size = serde_json::to_vec(evidence).map_or(usize::MAX, |bytes| bytes.len());
        if size > MAX_EVIDENCE_BYTES {
            return Err(DiscoveryError::Invalid("evidence: at most 16 KiB"));
        }
        total += size;
    }
    if total > MAX_TOTAL_EVIDENCE_BYTES {
        return Err(DiscoveryError::Invalid(
            "evidence: at most 48 KiB for all candidates",
        ));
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
    let courier: Option<(Uuid, String, Vec<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, name, discovery_rejected, discovered_url FROM providers
          WHERE code = $1 AND status = 'building' AND enabled AND discovery = 'searching'
          FOR UPDATE",
    )
    .bind(&code)
    .fetch_optional(&mut *tx)
    .await?;
    let live = match &courier {
        Some((id, ..)) => live_domains(&mut tx, *id).await?,
        None => Vec::new(),
    };
    let (name, rejected, hint) = courier
        .as_ref()
        .map(|(_, name, rejected, hint)| (name.as_str(), rejected.as_slice(), hint.as_deref()))
        .unwrap_or_default();
    let mut kept: Vec<(Value, &Value)> = Vec::new();
    let mut dropped: Vec<Value> = Vec::new();
    for (url, evidence) in candidates {
        let (url, host) = match checked_url(url, true) {
            Ok(checked) => checked,
            Err(_) => {
                // Never echoed: the address is the service's untrusted text.
                dropped.push(json!({ "host": null, "why": "not a public https address" }));
                continue;
            }
        };
        let domain = psl::registrable(&host);
        if single && is_rejected(rejected, &host) {
            // The task stays running: the service reports it failed (one try).
            return Err(DiscoveryError::Invalid(
                "url: a host an admin rejected for this courier",
            ));
        }
        let problem = if is_rejected(rejected, &host) {
            Some("rejected before")
        } else if kept
            .iter()
            .any(|(c, _)| c["domain"].as_str() == domain.as_deref())
        {
            Some("the same domain as a better candidate")
        } else {
            static_problem(name, &host, domain.as_deref(), &live)
        };
        if let Some(why) = problem {
            dropped.push(json!({ "host": host, "why": why }));
            continue;
        }
        let domain = domain.unwrap_or_default();
        let score = evidence
            .get("score")
            .and_then(Value::as_f64)
            .filter(|s| s.is_finite())
            .map_or(0.0, |s| s.clamp(-1000.0, 1000.0));
        kept.push((
            json!({
                "url": readable(&url), "host": host, "domain": domain,
                "sources": sources_of(evidence), "score": score,
                "secret_safe": secret_safe(name, &domain, evidence),
            }),
            evidence,
        ));
    }
    // A requester's link (a hint, `take_user_link`) puts first the candidate of its domain
    // that an independent source names too, with the link's own address. Never a site the
    // search did not find.
    if let Some(hint) = hint.filter(|h| h.starts_with("https://"))
        && let Some(hint_host) = host_of(hint)
        && !is_rejected(rejected, &hint_host)
        && let Some(hint_domain) = psl::registrable(&hint_host)
        && let Some(at) = kept
            .iter()
            .position(|(c, _)| confirms_hint(name, c, &hint_domain))
    {
        let (mut candidate, evidence) = kept.remove(at);
        candidate["url"] = json!(hint);
        candidate["host"] = json!(hint_host);
        if let Some(sources) = candidate["sources"].as_array_mut() {
            sources.push(json!("requester"));
        }
        kept.insert(0, (candidate, evidence));
    }
    let chosen = kept.first().map(|(c, _)| c.clone());
    sqlx::query(
        "UPDATE repair_tasks SET status = 'done', summary = $2, finished_at = now(),
                                 updated_at = now(), claim_token = NULL
          WHERE id = $1",
    )
    .bind(task_id)
    .bind(
        chosen
            .as_ref()
            .and_then(|c| c["url"].as_str())
            .unwrap_or("no candidate passed the checks"),
    )
    .execute(&mut *tx)
    .await?;
    let Some((provider_id, ..)) = courier else {
        tx.commit().await?;
        return Ok(Found::NoLongerSearching);
    };
    let list: Vec<Value> = kept.iter().map(|(c, _)| c.clone()).collect();
    // What the admins see: the chosen candidate's evidence (untrusted text, shown as data) and
    // why the others were dropped.
    let mut shown = kept
        .first()
        .map(|(_, evidence)| (*evidence).clone())
        .unwrap_or_else(|| json!({}));
    shown["dropped"] = json!(dropped);
    sqlx::query(
        "UPDATE providers SET site_candidates = $2, discovery_evidence = $3, updated_at = now()
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(json!(list))
    .bind(&shown)
    .execute(&mut *tx)
    .await?;
    let outcome = if let Some(chosen) = &chosen {
        choose(&mut tx, provider_id, chosen, false).await?;
        audit(
            &mut tx,
            Audit {
                actor_type: "engine",
                action: "provider.site_chosen",
                allowed: true,
                provider_id: Some(provider_id),
                details: Some(json!({
                    "task_id": task_id, "code": code, "host": chosen["host"],
                    "domain": chosen["domain"], "sources": chosen["sources"],
                    "candidates": list.len(), "dropped": dropped.len(),
                })),
                ..Audit::default()
            },
        )
        .await?;
        Found::Chosen
    } else {
        onboarding::give_up_in(&mut tx, provider_id, Some(SITE_NOT_FOUND_FAILURE), true).await?;
        audit(
            &mut tx,
            Audit {
                actor_type: "engine",
                action: "provider.site_not_found",
                allowed: false,
                provider_id: Some(provider_id),
                details: Some(json!({ "task_id": task_id, "code": code,
                                      "dropped": dropped.len() })),
                ..Audit::default()
            },
        )
        .await?;
        Found::NoneUsable
    };
    tx.commit().await?;
    if outcome == Found::Chosen {
        tracing::info!(courier = %code, "a site was chosen by the checks; it is built and proved now");
        if let Err(error) = onboarding::open_build_tasks(pool).await {
            tracing::error!(%error, courier = %code, "the build of a chosen site is asked for later");
        }
    } else {
        tracing::warn!(courier = %code, "no candidate site passed the checks; tried again later");
    }
    Ok(outcome)
}

/// The chosen site of a courier being built failed (its proof, or an admin's rejection), and
/// the next candidate that still passes the checks becomes the site (re-checked: a courier may
/// have gone live meanwhile). Returns the new host, or None when no candidate is left (the
/// caller decides what follows). `why` is kept for the admins.
///
/// `reject`: an admin's rejection is for good (`discovery_rejected`). A failed proof is only
/// recorded for this round (`proof_failed`): the site may have been down during its build, or
/// the build went wrong, so a new search in the next round may choose it again (review of
/// Phase 9: a site down for an hour was lost for good).
pub(crate) async fn next_candidate(
    conn: &mut PgConnection,
    provider_id: Uuid,
    why: &str,
    reject: bool,
) -> Result<Option<String>, sqlx::Error> {
    /// (name, tracking_url, discovery_rejected, site_candidates, this round's proof_failed)
    type Row = (String, Option<String>, Vec<String>, Value, Option<Value>);
    let row: Option<Row> = sqlx::query_as(
        "SELECT name, tracking_url, discovery_rejected, site_candidates,
                    discovery_evidence->'proof_failed'
               FROM providers WHERE id = $1 FOR UPDATE",
    )
    .bind(provider_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((name, url, mut rejected, candidates, failed_before)) = row else {
        return Ok(None);
    };
    let failed_host = url.as_deref().and_then(host_of);
    if reject
        && let Some(host) = &failed_host
        && !is_rejected(&rejected, host)
    {
        rejected.push(host.clone());
    }
    // This round's failed sites (and this one) are not chosen again in it.
    let mut skipped: Vec<String> = failed_before
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|f| f["host"].as_str().map(str::to_owned))
        .collect();
    skipped.extend(failed_host.clone());
    sqlx::query(
        "UPDATE providers SET discovery_rejected = $2,
                discovery_evidence = jsonb_set(COALESCE(discovery_evidence, '{}'::jsonb),
                    '{proof_failed}',
                    COALESCE(discovery_evidence->'proof_failed', '[]'::jsonb)
                        || jsonb_build_array(jsonb_build_object('host', $3::text, 'why', $4::text))),
                updated_at = now()
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(&rejected)
    .bind(&failed_host)
    .bind(why)
    .execute(&mut *conn)
    .await?;
    let live = live_domains(conn, provider_id).await?;
    let next = candidates.as_array().into_iter().flatten().find(|c| {
        let host = c["host"].as_str().unwrap_or_default();
        !host.is_empty()
            && !is_rejected(&rejected, host)
            && !is_rejected(&skipped, host)
            && static_problem(&name, host, psl::registrable(host).as_deref(), &live).is_none()
    });
    let Some(next) = next.cloned() else {
        return Ok(None);
    };
    // The failed site's try is not counted: the next candidate starts its own round.
    choose(conn, provider_id, &next, true).await?;
    audit(
        &mut *conn,
        Audit {
            actor_type: "engine",
            action: "provider.site_chosen",
            allowed: true,
            provider_id: Some(provider_id),
            details: Some(json!({ "host": next["host"], "domain": next["domain"],
                                  "sources": next["sources"], "after": failed_host })),
            ..Audit::default()
        },
    )
    .await?;
    Ok(next["host"].as_str().map(str::to_owned))
}

/// What a candidate's failed proof records when the AI found no tracking on it.
pub(crate) const NO_TRACKING_THERE_WORDS: &str = "the AI found no tracking on it";

/// Whether every candidate of this round failed only because the AI found no tracking on it
/// (Phase 10, B2): then the courier has no online tracking, rather than a wrong set of
/// candidates. When so, the round's record is cleared, so the re-check after
/// `ENGINE_NO_TRACKING_RECHECK_DAYS` starts a fresh round on the same site.
pub(crate) async fn take_round_without_tracking(
    conn: &mut PgConnection,
    provider_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let failed: Option<Value> = sqlx::query_scalar(
        "SELECT discovery_evidence->'proof_failed' FROM providers WHERE id = $1",
    )
    .bind(provider_id)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    let all_without_tracking = failed
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(|f| !f.is_empty() && f.iter().all(|e| e["why"] == NO_TRACKING_THERE_WORDS));
    if all_without_tracking {
        sqlx::query(
            "UPDATE providers SET discovery_evidence = discovery_evidence - 'proof_failed',
                                  updated_at = now()
              WHERE id = $1",
        )
        .bind(provider_id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(all_without_tracking)
}

/// No candidate is left for a courier being built: it searches again in its next round, and
/// fails for now (Phase 7.4 rounds; a wrong set of candidates is no verdict on the courier).
pub(crate) async fn none_left(
    conn: &mut PgConnection,
    provider_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE providers SET discovery = 'searching', discovered_url = NULL, tracking_url = NULL,
                              hosts = '{}', domain = NULL, site_approved_by = NULL,
                              site_secret_safe = false, site_proven_at = NULL,
                              site_candidates = '[]', updated_at = now()
          WHERE id = $1",
    )
    .bind(provider_id)
    .execute(&mut *conn)
    .await?;
    super::credentials::hold_again(&mut *conn, provider_id).await?;
    onboarding::give_up_in(conn, provider_id, Some(SITE_NOT_FOUND_FAILURE), true).await
}

/// The sources that name a site independently of its own address: a source that is only a
/// domain made from the courier's name (`guess`) is not one (Phase 10, R1).
pub const INDEPENDENT_SOURCES: [&str; 3] = ["wikidata", "keyless", "tavily"];

/// What the `site_chosen` alert says of a site the build proved that no independent source
/// names (Phase 10, R1).
pub const GUESSED_SITE_NOT_TRUSTED: &str = "found only by trying a domain made from the \
     courier's name: whoever registered it could prove it with a number of their own, so no \
     login is sent there until a platform admin confirms it (courier approve)";

/// The build proved the courier's chosen site (Phase 9, 1.4): the made-up number was "not
/// found" and the requester's own number gave events. Held logins may now be sent there, and
/// the admins are told which site was chosen (they can still reject it).
///
/// Hostile (Phase 10, R1): anyone may register a domain that is exactly a courier's name, run
/// a site there and prove it with a number of their own. A site that only the guess named
/// (no Wikidata, no search) still gives its requester the first result and its adapter is
/// built, but it is not proven: no login of anybody is sent there until a platform admin
/// confirms it. The alert tells the admins so.
pub(crate) async fn proven(
    conn: &mut PgConnection,
    task_id: Uuid,
    code: &str,
) -> Result<(), sqlx::Error> {
    let row: Option<(Uuid, Vec<String>, Option<String>, Value)> = sqlx::query_as(
        "SELECT id, hosts, domain, site_candidates FROM providers
          WHERE code = $1 AND site_approved_by = 'auto' AND site_proven_at IS NULL
          FOR UPDATE",
    )
    .bind(code)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((provider_id, hosts, domain, candidates)) = row else {
        return Ok(());
    };
    let host = hosts.first().cloned().unwrap_or_default();
    let sources = candidates
        .as_array()
        .and_then(|c| c.iter().find(|c| c["host"] == host.as_str()))
        .map(|c| c["sources"].clone())
        .unwrap_or_else(|| json!([]));
    let independent = sources
        .as_array()
        .is_some_and(|s| s.iter().any(|v| INDEPENDENT_SOURCES.iter().any(|k| v == k)));
    let mut details = json!({
        "code": code, "host": host, "domain": domain, "sources": sources,
        "trial": "events for the requester's number; the made-up number not found twice",
        "task_id": task_id,
    });
    if independent {
        sqlx::query(
            "UPDATE providers SET site_proven_at = now(), updated_at = now() WHERE id = $1",
        )
        .bind(provider_id)
        .execute(&mut *conn)
        .await?;
        details["held_secrets_released"] =
            json!(super::credentials::release_held(&mut *conn, provider_id).await?);
    } else {
        details["proven"] = json!(false);
        details["not_proven"] = json!(GUESSED_SITE_NOT_TRUSTED);
        tracing::warn!(courier = %code, %host,
            "the build proved a site only the guess named; it waits for an admin's confirmation");
    }
    sqlx::query("SELECT raise_alert('site_chosen', $1, $2, $3)")
        .bind(code)
        .bind(details)
        .bind(task_id.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(())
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
    // An override (Phase 9): a site waiting from before, a site the system chose by itself (in
    // any state), or the admin's own address for a courier without an adapter.
    type Row = (
        Uuid,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        bool,
        Option<String>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT id, discovered_url, tracking_url, status, site_approved_by,
                    EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = providers.id),
                    discovery
               FROM providers
              WHERE code = $1 AND (discovery = 'waiting' OR site_approved_by = 'auto'
                                   OR status IN ('building', 'failed', 'no_online_tracking'))
              FOR UPDATE",
    )
    .bind(code)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((provider_id, discovered, tracking, status, approved_by, has_adapter, discovery)) =
        row
    else {
        return Err(DiscoveryError::NotWaiting);
    };
    let waiting = discovery.as_deref() == Some("waiting");
    let auto = approved_by.as_deref() == Some("auto");
    if has_adapter {
        // A live courier's adapter is fenced to its approved host: its address is not changed
        // here. Its automatically chosen site may be confirmed as the admin's own.
        if own.is_some() || !auto {
            return Err(DiscoveryError::NotWaiting);
        }
    } else if own.is_none() && status != "building" && !auto {
        return Err(DiscoveryError::NotWaiting);
    }
    let found_url = match (own.is_some(), status.as_str(), auto) {
        // The admin's own address: nothing found is needed.
        (true, ..) => discovered.or(tracking).unwrap_or_default(),
        // The automatically chosen site, confirmed as the admin's.
        (false, _, true) => tracking.or(discovered).unwrap_or_default(),
        // A site waiting from before.
        (false, "building", false) if waiting => discovered.unwrap_or_default(),
        _ => return Err(DiscoveryError::NotWaiting),
    };
    if own.is_none() && found_url.is_empty() {
        return Err(DiscoveryError::NotWaiting);
    }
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
    // A courier without an adapter that had failed or had no online tracking is built from
    // the admin's address now; a live courier keeps its status.
    sqlx::query(
        "UPDATE providers SET discovery = 'approved', tracking_url = $2, hosts = ARRAY[$3::text],
                              notes = COALESCE(NULLIF(notes, ''), 'Tracked at ' || $2),
                              discovery_decided_by = $4, discovery_decided_at = now(),
                              site_approved_by = 'admin', domain = $5, updated_at = now(),
                              status = CASE WHEN $6 THEN status ELSE 'building' END,
                              build_started_at = CASE WHEN $6 OR status = 'building'
                                                      THEN build_started_at ELSE now() END,
                              build_failure = CASE WHEN $6 THEN build_failure END,
                              next_round_at = CASE WHEN $6 THEN next_round_at END,
                              no_tracking_reason = CASE WHEN $6 THEN no_tracking_reason END,
                              no_tracking_by = CASE WHEN $6 THEN no_tracking_by END,
                              no_tracking_since = CASE WHEN $6 THEN no_tracking_since END,
                              recheck_at = CASE WHEN $6 THEN recheck_at END
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(&url)
    .bind(&host)
    .bind(decider.user_id)
    .bind(&domain)
    .bind(has_adapter)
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

/// What a rejection did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejected {
    /// No site is left: the search starts over.
    SearchingAgain,
    /// Too many sites were rejected in this round: the courier failed.
    Failed,
    /// The next candidate the system found is the courier's site now, and is built.
    NextCandidate,
    /// The courier already had an adapter for the rejected site: it is switched off, and its
    /// requests are told it is not available.
    SwitchedOff,
}

/// Rejects a courier's site (an override, Phase 9): one waiting from before, or one the system
/// chose by itself in any state. Its host is never taken again. A courier being built moves to
/// the next candidate, or searches again when none is left; after `MAX_REJECTIONS` in a round
/// it is marked failed. A courier that already has an adapter for the site is switched off.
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
    type Row = (
        Uuid,
        Option<String>,
        Option<String>,
        Vec<String>,
        String,
        Option<String>,
        bool,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT id, discovered_url, tracking_url, discovery_rejected, status, site_approved_by,
                EXISTS (SELECT 1 FROM adapters a WHERE a.provider_id = providers.id)
           FROM providers
          WHERE code = $1 AND ((status = 'building' AND discovery = 'waiting')
                               OR site_approved_by = 'auto')
          FOR UPDATE",
    )
    .bind(code)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((provider_id, discovered, tracking, mut rejected, status, approved_by, has_adapter)) =
        row
    else {
        return Err(DiscoveryError::NotWaiting);
    };
    let auto = approved_by.as_deref() == Some("auto");
    let found_url = if auto {
        tracking.or(discovered).unwrap_or_default()
    } else {
        discovered.unwrap_or_default()
    };
    // A found address always has a host (checked when it was found); the whole address is
    // remembered otherwise, so the rejection still counts.
    let host = host_of(&found_url).unwrap_or_else(|| found_url.chars().take(253).collect());
    if !is_rejected(&rejected, &host) {
        rejected.push(host.clone());
    }
    let details = json!({ "code": code, "host": host, "reason": reason,
                          "rejected": rejected.len() });
    audit(
        &mut tx,
        Audit {
            actor_type: "admin",
            actor_id: decider.audit_id(),
            action: "provider.site_rejected",
            allowed: true,
            provider_id: Some(provider_id),
            details: Some(details.clone()),
            ..Audit::default()
        },
    )
    .await?;
    if auto && has_adapter {
        // Its adapter reads that site: it stops at once, and its requests are told plainly.
        sqlx::query(
            "UPDATE providers SET enabled = false, discovery_rejected = $2,
                                  discovery_decided_by = $3, discovery_decided_at = now(),
                                  updated_at = now()
              WHERE id = $1",
        )
        .bind(provider_id)
        .bind(&rejected)
        .bind(decider.user_id)
        .execute(&mut *tx)
        .await?;
        audit(
            &mut tx,
            Audit {
                actor_type: "admin",
                actor_id: decider.audit_id(),
                action: "provider.site_revoked",
                allowed: true,
                provider_id: Some(provider_id),
                details: Some(details),
                ..Audit::default()
            },
        )
        .await?;
        tx.commit().await?;
        tracing::warn!(courier = %code, "an admin rejected a live courier's chosen site; switched off");
        return Ok(Rejected::SwitchedOff);
    }
    sqlx::query(
        "UPDATE providers SET discovery_rejected = $2, discovery_decided_by = $3,
                              discovery_decided_at = now(), updated_at = now()
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(&rejected)
    .bind(decider.user_id)
    .execute(&mut *tx)
    .await?;
    if auto
        && next_candidate(&mut tx, provider_id, "rejected by an admin", true)
            .await?
            .is_some()
    {
        tx.commit().await?;
        if status == "building"
            && let Err(error) = onboarding::open_build_tasks(pool).await
        {
            tracing::error!(%error, courier = %code, "the build of the next candidate is asked for later");
        }
        return Ok(Rejected::NextCandidate);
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
    let outcome = if earlier >= MAX_REJECTIONS as i64 {
        Rejected::Failed
    } else {
        Rejected::SearchingAgain
    };
    sqlx::query(
        "UPDATE providers SET discovery = 'searching', discovered_url = NULL,
                              discovery_evidence = NULL, tracking_url = NULL, hosts = '{}',
                              domain = NULL, site_approved_by = NULL, site_secret_safe = false,
                              site_proven_at = NULL, site_candidates = '[]',
                              status = CASE WHEN $2 THEN 'failed' ELSE 'building' END,
                              build_failure = CASE WHEN $2 THEN $3 END,
                              updated_at = now()
          WHERE id = $1",
    )
    .bind(provider_id)
    .bind(outcome == Rejected::Failed)
    .bind(REJECTED_FAILURE)
    .execute(&mut *tx)
    .await?;
    super::credentials::hold_again(&mut tx, provider_id).await?;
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
    /// Phase 9: the candidates that passed the Engine's checks, best first (no page text);
    /// why others were dropped and which failed their proof are in `evidence` (`dropped`,
    /// `proof_failed`).
    pub candidates: Value,
    /// The chosen site may receive a requester's login before a proof (strong checks), and
    /// when the build proved it.
    pub site_secret_safe: bool,
    pub site_proven_at: Option<Timestamp>,
}

/// Whether held secrets may be released to the courier's site for every organization (the
/// view of [`site_trusted!`](crate::services) without the adder's own organization).
macro_rules! trusted_by_everyone {
    () => {
        "(site_approved_by IS NOT DISTINCT FROM 'admin'
          OR (site_approved_by = 'auto' AND (site_proven_at IS NOT NULL OR site_secret_safe)))"
    };
}

macro_rules! view_sql {
    () => {
        concat!(
            "SELECT code, name, status, discovery, discovered_url,
                discovery_evidence AS evidence, discovery_rejected AS rejected_hosts,
                tracking_url, discovery_decided_at AS decided_at, build_failure,
                held_secrets, site_approved_by, domain,
                held_secrets AND NOT ",
            trusted_by_everyone!(),
            " AS confirm_needed,
                pending_host, pending_host_source,
                CASE pending_host_source WHEN 'user_link' THEN 'a user gave this link'
                                         WHEN 'agent' THEN 'the AI asked for this host' END
                    AS pending_host_note,
                doc_hosts, tracking_url_rest IS NOT NULL AS has_hidden_query,
                site_candidates AS candidates, site_secret_safe, site_proven_at
           FROM (SELECT p.*,
                        EXISTS (SELECT 1 FROM provider_credentials c
                                 WHERE c.provider_id = p.id AND c.revoked_at IS NULL
                                   AND c.held_at IS NOT NULL) AS held_secrets
                   FROM providers p) p"
        )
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
             OR (enabled AND held_secrets AND NOT ",
        trusted_by_everyone!(),
        ")
             OR pending_host IS NOT NULL
          ORDER BY created_at, code LIMIT 200"
    ))
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same pairs as the repair service's test_discover.py
    /// (`test_the_name_rule_matches_the_engines`): both sides must agree.
    const PAIRS: [(&str, &str, bool); 13] = [
        ("Acme Ship", "acmeship.example", true),
        ("Acme Ship", "acme-ship.example", true),
        ("Acme Ship", "acmeshiptracking.example", true),
        ("Shree Maruti Courier", "shreemaruticourier.com", true),
        ("Shree Maruti Courier", "maruti.com", false),
        ("Azeem Transport", "besttransport.com", false),
        ("Azeem Transport", "azeemtransport.in", true),
        ("Express Cargo", "cargo.example", true),
        ("Sky King Logistics", "skyking.co", true),
        ("Sky King Logistics", "kingdom.co", false),
        ("DTDC", "dtdc.in", true),
        ("Ab", "abcourier.com", false),
        (
            "North Superfast Service Limited",
            "northsuperfastservice.com",
            true,
        ),
    ];

    #[test]
    fn the_name_rule_matches_the_repair_services() {
        for (name, domain, expected) in PAIRS {
            assert_eq!(name_in_domain(name, domain), expected, "{name} / {domain}");
        }
    }

    #[test]
    fn only_a_domain_that_is_exactly_the_name_counts_as_the_name() {
        assert!(domain_is_the_name("Sky King", "skyking.example"));
        assert!(domain_is_the_name("Sky King Logistics", "skyking.co"));
        assert!(domain_is_the_name("Sky King", "sky-king.example"));
        assert!(!domain_is_the_name("Sky King", "skykingtracking.example"));
        assert!(!domain_is_the_name("Ab", "ab.com"));
        // The legal form is not part of the name (2026-12-09): the site of "North Superfast
        // Service Limited" is northsuperfastservice.com.
        assert!(domain_is_the_name(
            "North Superfast Service Limited",
            "northsuperfastservice.com"
        ));
        assert!(domain_is_the_name(
            "North Superfast Service Pvt Ltd",
            "north-superfast-service.in"
        ));
        assert!(domain_is_the_name("Acme Corp", "acme.example"));
        assert!(name_in_domain("Acme Corp", "acme.example"));
        // Still not a longer or a different label.
        assert!(!domain_is_the_name(
            "North Superfast Service Limited",
            "northsuperfastservicelimitedtracking.com"
        ));
        assert!(!domain_is_the_name("Limited", "ltd.example"));
    }

    #[test]
    fn a_secret_safe_site_needs_every_strong_sign_and_no_bot_wall() {
        let strong = json!({ "sources": ["guess"], "name_on_page": true,
                             "tracking_signals": ["track"] });
        assert!(secret_safe("Sky King", "skyking.example", &strong));
        // A login form counts like a tracking form.
        let login = json!({ "name_on_page": true, "tracking_signals": [], "login_form": true });
        assert!(secret_safe("Sky King", "skyking.example", &login));
        for (domain, evidence) in [
            // Not exactly the name, and not Wikidata's site.
            ("skykingnow.example", strong.clone()),
            (
                "skyking.example",
                json!({ "name_on_page": false, "tracking_signals": ["track"] }),
            ),
            (
                "skyking.example",
                json!({ "name_on_page": true, "tracking_signals": [] }),
            ),
            (
                "skyking.example",
                json!({ "name_on_page": "yes", "tracking_signals": ["track"] }),
            ),
            (
                "skyking.example",
                json!({ "name_on_page": true, "tracking_signals": ["track"], "bot_wall": "datadome" }),
            ),
        ] {
            assert!(
                !secret_safe("Sky King", domain, &evidence),
                "{domain} {evidence}"
            );
        }
        // Wikidata's own website, with a domain that only carries the name.
        let wikidata = json!({ "sources": ["wikidata"], "official_website": "https://www.skykingnow.example/",
                               "name_on_page": true, "tracking_signals": ["track"] });
        assert!(secret_safe("Sky King", "skykingnow.example", &wikidata));
        let other = json!({ "sources": ["wikidata"], "official_website": "https://elsewhere.example/",
                            "name_on_page": true, "tracking_signals": ["track"] });
        assert!(!secret_safe("Sky King", "skykingnow.example", &other));
    }
}
