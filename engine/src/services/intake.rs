//! Phase 3: one intake. A user gives a courier's name, a tracking number and whatever the courier
//! gave them, without knowing what each thing is; this module sorts it out. It is deterministic:
//! no AI decides anything here.
//!
//! - A key or password pasted where a tracking number, reference or name belongs is refused
//!   before it is stored or logged anywhere ([`looks_like_key`]).
//! - The extras become secret fields, kept encrypted and held until the courier's site is
//!   approved ([`classify`]); of a link only the scheme, host and path stay readable.
//! - The courier's name is matched against the couriers the caller may see, ignoring case,
//!   spaces and punctuation ([`normalise`], [`match_courier`]). A near match is only ever
//!   suggested, never picked silently.

use serde_json::Value;
use sqlx::PgConnection;
use unicode_normalization::UnicodeNormalization;

use super::api_keys::Caller;
use super::credentials::{self, SecretFields};
use super::onboarding::{host_of, public_host};
use crate::api::dto::Extras;
use crate::domain::tracking_number;

/// What the API answers for a value that looks like a key in a plain field.
pub const KEY_IN_PLAIN_FIELD: &str = "this looks like a key or password, not a tracking number: \
     give it as an extra (courier track --extra)";

/// Prefixes keys of well-known services start with (case-sensitive: `AKIA` is AWS's, `akia` is
/// no key).
const KEY_PREFIXES: [&str; 17] = [
    "sk-",
    "sk_live_",
    "sk_test_",
    "pk_live_",
    "rk_live_",
    "ghp_",
    "gho_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "AKIA",
    "AIza",
    "ya29.",
    "Bearer ",
    "Basic ",
];

/// Whether a value typed into a plain field is most likely a key, token or password. It looks
/// at the raw input, before it is upper-cased: couriers print their numbers in one case, keys
/// mix both.
pub fn looks_like_key(raw: &str) -> bool {
    let value = raw.trim();
    if KEY_PREFIXES.iter().any(|p| value.starts_with(p)) {
        return true;
    }
    // A JWT: three base64url parts, the header starting with `{"` (base64 `eyJ`).
    let parts: Vec<&str> = value.split('.').collect();
    if parts.len() == 3
        && parts[0].starts_with("eyJ")
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'=')
        })
    {
        return true;
    }
    // Mixed case and digits in one long word. Counted per word: a number may now hold
    // spaces, and "Consignment No. 1234567890" typed in natural case is no key, while a key
    // pasted after a word ("token Ab1Cd2...") still is.
    if value.split_whitespace().any(|word| {
        word.chars().count() >= 24
            && word.chars().any(|c| c.is_ascii_lowercase())
            && word.chars().any(|c| c.is_ascii_uppercase())
            && word.chars().any(|c| c.is_ascii_digit())
    }) {
        return true;
    }
    // Long lower-case hex with at least one letter: a hash or token. All digits is a number
    // (FedEx prints 34-digit ones).
    if value.len() >= 32
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && value.bytes().any(|b| (b'a'..=b'f').contains(&b))
    {
        return true;
    }
    is_uuid(value)
}

fn is_uuid(value: &str) -> bool {
    let groups: Vec<&str> = value.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, len)| g.len() == len && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// What the extras of a tracking request became.
#[derive(Debug, Default)]
pub struct Intake {
    /// Encrypted and held at once (`credentials::hold_in`). Field names only are ever shown.
    pub secrets: SecretFields,
    /// The link's scheme, host and path: the only part of it kept readable, and only when its
    /// host is a public one.
    pub link: Option<String>,
    /// Further tracking numbers, checked and trimmed but otherwise as typed: each its own
    /// request on the same courier. The request parses each once more, so a label such as
    /// "(LR)" is taken off exactly once and its number type is kept.
    pub extra_numbers: Vec<String>,
}

/// A refused extra: (field, problem). Neither ever holds the value.
pub type IntakeError = (&'static str, &'static str);

/// Sorts the extras of a request.
pub fn classify(extras: &Extras) -> Result<Intake, IntakeError> {
    let mut intake = Intake::default();
    let slots = [
        ("api_key", &extras.api_key),
        ("token", &extras.token),
        ("username", &extras.username),
        ("password", &extras.password),
        ("client_id", &extras.client_id),
        ("client_secret", &extras.client_secret),
        ("account_code", &extras.account_code),
    ];
    for (name, slot) in slots {
        let Some(secret) = slot else { continue };
        let value = secret.expose();
        // Kept as typed: a password may begin or end with a space. Only an empty one is none.
        if value.is_empty() {
            continue;
        }
        if value.chars().count() > 2000 || value.chars().any(crate::text::unsafe_to_show) {
            return Err((
                name,
                "1 to 2000 characters, without control characters or text-direction marks",
            ));
        }
        intake
            .secrets
            .insert(name.to_string(), Value::String(value.to_string()));
    }
    if let Some(link) = &extras.link {
        let link = link.expose().trim();
        if link.chars().count() > 500 {
            return Err(("link", "at most 500 characters"));
        }
        if !link.is_empty() {
            let (plain, secret) = split_link(link);
            intake.link = plain;
            if secret {
                intake
                    .secrets
                    .insert("link_full".into(), Value::String(link.to_string()));
            }
        }
    }
    if extras.extra_tracking_numbers.len() > 5 {
        return Err(("extra_tracking_numbers", "at most 5"));
    }
    for extra in &extras.extra_tracking_numbers {
        if looks_like_key(extra) {
            return Err(("extra_tracking_numbers", KEY_IN_PLAIN_FIELD));
        }
        let parsed = tracking_number::parse(extra).map_err(|problem| {
            (
                "extra_tracking_numbers",
                // The problem names a rule, never the value.
                problem,
            )
        })?;
        // "AB 12" and "ab-12" are one number: compared by key, the first spelling is kept.
        if !intake
            .extra_numbers
            .iter()
            .any(|n| tracking_number::parse(n).is_ok_and(|other| other.key == parsed.key))
        {
            intake.extra_numbers.push(extra.trim().to_string());
        }
    }
    if !intake.secrets.is_empty() {
        // Field names are this module's own; only the size can fail.
        credentials::validate_secret(&intake.secrets).map_err(|_| ("extras", "too large"))?;
    }
    Ok(intake)
}

/// The readable part of a link, and whether the whole link must be kept secret. Only
/// `scheme://host[:port]/` stays readable, and only for a public host: the host is all the
/// site's approval needs. Any path, query or fragment keeps the whole link secret: couriers'
/// share links carry short opaque tokens in the path (`/s/7f3a9c1e`) that no key-shape test
/// can tell from a page's name (review of Phase 4). A user part, or a host that is not public,
/// keeps the whole link secret with nothing readable. Fails closed.
pub fn split_link(link: &str) -> (Option<String>, bool) {
    let Some(host) = host_of(link).filter(|h| public_host(h)) else {
        return (None, true);
    };
    let (scheme, rest) = match link.split_once("://") {
        Some(parts) => parts,
        None => return (None, true),
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let port = rest[..authority_end]
        .split_once(':')
        .map(|(_, port)| format!(":{port}"))
        .unwrap_or_default();
    let after = &rest[authority_end..];
    let plain = format!("{}://{host}{port}/", scheme.to_ascii_lowercase());
    (Some(plain), !after.is_empty() && after != "/")
}

/// An admin's tracking address cut in two (Phase 6, the critique's leak): `plain` is
/// `scheme://host[:port]/path`, kept readable (it names the page, which the AI must reach);
/// `rest` is the query and fragment (`?k=v#x`), which can hold a customer's key and is stored
/// encrypted (`credentials::seal_for_provider`). None when the address has no public host. A
/// requester's link keeps its stricter rule ([`split_link`]: even its path stays secret).
pub fn split_url_keep_path(url: &str) -> Option<(String, String)> {
    let url = url.trim();
    let host = host_of(url).filter(|h| public_host(h))?;
    let (scheme, rest) = url.split_once("://")?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let port = rest[..authority_end]
        .split_once(':')
        .map(|(_, port)| format!(":{port}"))
        .unwrap_or_default();
    let after = &rest[authority_end..];
    let cut = after.find(['?', '#']).unwrap_or(after.len());
    let path = if after[..cut].is_empty() {
        "/"
    } else {
        &after[..cut]
    };
    let plain = format!("{}://{host}{port}{path}", scheme.to_ascii_lowercase());
    Some((plain, after[cut..].to_string()))
}

/// A courier name, made comparable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Normalised {
    /// Latin letters and digits only, lower case: "Sky-King" and "SKY KING" are both `skyking`.
    pub key: String,
    /// `key` without one trailing generic word ("courier", "express", ...), never empty.
    pub stripped: String,
    /// The name has a letter outside ASCII. Its Latin letters alone could name another
    /// courier (`Ѕkyking` with a Cyrillic Ѕ is not `kyking`, nor `skyking`), so it matches only
    /// in full ([`Normalised::full`]) and never nearly.
    pub non_latin: bool,
    /// Every letter and digit, of any script, after NFKC and lower case.
    pub full: String,
    /// `key` without the legal form's words ("North Superfast Service Limited" is
    /// `northsuperfastservice`); `key` itself when that leaves nothing.
    pub core: String,
    /// The words that tell the courier apart (2026-12-09): ASCII words without the legal form
    /// and the generic words ("courier", "express", "service", ...); every word when that
    /// leaves none. Compared word by word for a near match.
    pub words: Vec<String>,
}

/// Words of a courier's name that do not tell it apart: dropped from the words compared (and
/// one of them from the end of `stripped`). The legal form's words are
/// `discovery::LEGAL_WORDS`, shared with the site search.
const GENERIC_WORDS: [&str; 10] = [
    "couriers",
    "courier",
    "express",
    "logistics",
    "cargo",
    "parcel",
    "delivery",
    "shipping",
    "services",
    "service",
];

fn legal(word: &str) -> bool {
    super::discovery::LEGAL_WORDS.contains(&word)
}

pub fn normalise(name: &str) -> Normalised {
    // NFKC folds full-width letters (ＳＫＹ) and ligatures into plain ones.
    let folded: String = name.nfkc().collect::<String>().to_lowercase();
    let non_latin = folded.chars().any(|c| c.is_alphabetic() && !c.is_ascii());
    let full: String = folded
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(100)
        .collect();
    let key: String = folded
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .take(100)
        .collect();
    let all_words: Vec<String> = folded
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|w| !w.is_empty())
        .take(20)
        .map(str::to_owned)
        .collect();
    let without_legal: Vec<String> = all_words.iter().filter(|w| !legal(w)).cloned().collect();
    let core: String = if without_legal.is_empty() {
        key.clone()
    } else {
        without_legal.concat().chars().take(100).collect()
    };
    let telling: Vec<String> = without_legal
        .iter()
        .filter(|w| !GENERIC_WORDS.contains(&w.as_str()))
        .cloned()
        .collect();
    let words = if !telling.is_empty() {
        telling
    } else if !without_legal.is_empty() {
        without_legal
    } else {
        all_words
    };
    let stripped = GENERIC_WORDS
        .iter()
        .find_map(|word| core.strip_suffix(word).filter(|rest| !rest.is_empty()))
        .unwrap_or(&key)
        .to_string();
    Normalised {
        key,
        stripped,
        non_latin,
        full,
        core,
        words,
    }
}

/// Edit distance with adjacent swaps (optimal string alignment), of at most 100 characters
/// each: "skykign" is one edit from "skyking".
pub fn damerau(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().take(100).collect();
    let b: Vec<char> = b.chars().take(100).collect();
    let (n, m) = (a.len(), b.len());
    let mut d = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=n {
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = best;
        }
    }
    d[n][m]
}

/// The edits two words of a name may be apart and still be taken as one (2026-12-09): none
/// for a word under three letters, one up to five letters, two from six. Never as many edits
/// as the shorter word has letters.
fn word_limit(a: &str, b: &str) -> usize {
    let (short, long) = (a.len().min(b.len()), a.len().max(b.len()));
    let limit = match long {
        0..=2 => 0,
        3..=5 => 1,
        _ => 2,
    };
    if short < 3 { 0 } else { limit.min(short - 1) }
}

/// How far two words are, if near enough to be one ([`word_limit`]).
fn word_distance(a: &str, b: &str) -> Option<usize> {
    if a == b {
        return Some(0);
    }
    let limit = word_limit(a, b);
    if limit == 0 || a.len().abs_diff(b.len()) > limit {
        return None;
    }
    let distance = damerau(a, b);
    (distance <= limit).then_some(distance)
}

/// Whether the typed words are the candidate's, word by word, each nearly the same (a typo
/// each), two typed words possibly one of the candidate's ("super fast" / "superfast") or the
/// other way round. Returns the edits it took. Generic words are dropped first on both sides;
/// a typed word that is a typo of a generic one ("couer" for "courier") is dropped too.
fn words_distance(typed: &[String], theirs: &[String]) -> Option<usize> {
    let typed: Vec<&String> = typed
        .iter()
        .filter(|w| {
            !GENERIC_WORDS
                .iter()
                .any(|generic| word_distance(w, generic).is_some())
                || typed.len() == 1
        })
        .collect();
    let (n, m) = (typed.len(), theirs.len());
    if n == 0 || m == 0 || n > 8 || m > 8 {
        return None;
    }
    // best[i][j]: the fewest edits matching typed[..i] with theirs[..j].
    let mut best = vec![vec![None::<usize>; m + 1]; n + 1];
    best[0][0] = Some(0);
    for i in 0..=n {
        for j in 0..=m {
            let Some(here) = best[i][j] else { continue };
            let mut step = |ni: usize, nj: usize, cost: Option<usize>| {
                if let Some(cost) = cost {
                    let total = here + cost;
                    if best[ni][nj].is_none_or(|b| total < b) {
                        best[ni][nj] = Some(total);
                    }
                }
            };
            if i < n && j < m {
                step(i + 1, j + 1, word_distance(typed[i], &theirs[j]));
            }
            if i + 1 < n && j < m {
                let joined = format!("{}{}", typed[i], typed[i + 1]);
                step(i + 2, j + 1, word_distance(&joined, &theirs[j]));
            }
            if i < n && j + 1 < m {
                let joined = format!("{}{}", theirs[j], theirs[j + 1]);
                step(i + 1, j + 2, word_distance(typed[i], &joined));
            }
        }
    }
    best[n][m]
}

/// How near the typed name is to one form of a courier's name, all letters run together: by
/// the edits allowed for its length (one from six letters, two from ten), or, from four
/// letters, by their share (at most a quarter of the longer one changed): "fedx" / "fedex".
fn squashed_distance(typed: &str, form: &str) -> Option<usize> {
    if typed.is_empty() || form.is_empty() {
        return None;
    }
    let distance = damerau(typed, form);
    let limit = match typed.len() {
        n if n >= 10 => 2,
        n if n >= 6 => 1,
        _ => 0,
    };
    let longer = typed.len().max(form.len());
    let by_share = typed.len().min(form.len()) >= 4 && distance * 4 <= longer;
    (distance <= limit || by_share).then_some(distance)
}

/// A courier offered to pick from: its code, name and status (`live`, `building`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub code: String,
    pub name: String,
    pub status: String,
}

/// What a typed courier name matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Match {
    /// Exactly one courier: its code.
    Known(String),
    /// Several, or only near ones, for the caller to pick from.
    Suggest(Vec<Suggestion>),
    Unknown,
}

#[derive(sqlx::FromRow)]
struct Candidate {
    code: String,
    name: String,
    status: String,
    /// Whether it may be offered on a near match: a live courier, the caller's
    /// organization's own, or (for a platform admin) any. A courier somebody else added stays
    /// hidden until it is live, so a mistyped name nobody else uses is offered to nobody
    /// else (2026-12-09: a platform admin's typo was suggested to every organization).
    suggestible: bool,
    aliases: Vec<String>,
    /// The spellings the caller's organization picked this courier for from a "did you mean"
    /// (`remember_choice`): its own, never another organization's.
    chosen: Vec<String>,
}

/// Matches a typed name against the couriers the caller may see: live ones, those of the
/// caller's own organization, those the platform added, and for a platform admin all switched
/// on. Another organization's courier being built is never a candidate, so it is never named
/// to a stranger (critique M8). There are a few hundred couriers at most: matched here.
pub async fn match_courier(
    conn: &mut PgConnection,
    typed: &Normalised,
    caller: &Caller,
) -> Result<Match, sqlx::Error> {
    let rows = sqlx::query_as::<_, Candidate>(
        "SELECT p.code, p.name, p.status,
                ($2 OR p.status = 'live'
                 OR (p.added_by_organization IS NOT NULL AND p.added_by_organization = $1))
                    AS suggestible,
                COALESCE((SELECT array_agg(a.normalized) FROM provider_aliases a
                           WHERE a.provider_id = p.id), '{}') AS aliases,
                COALESCE((SELECT array_agg(c.normalized) FROM provider_name_choices c
                           WHERE c.provider_id = p.id
                             AND c.organization_id IS NOT DISTINCT FROM $1), '{}') AS chosen
           FROM providers p
          WHERE p.enabled AND p.kind = 'courier'
            AND ($2 OR p.status = 'live' OR p.added_by_organization IS NULL
                 OR p.added_by_organization = $1)
          ORDER BY p.code",
    )
    .bind(caller.organization_id)
    .bind(caller.is_admin())
    .fetch_all(conn)
    .await?;
    Ok(match_among(typed, &rows))
}

/// Remembers that the caller's organization (none: the platform admins) picked the courier
/// `code` for the typed name from a "did you mean" (2026-12-09): the next time anyone of it
/// types that name, it is that courier, without asking. Only when the name really offered it:
/// a typed name the courier matches exactly needs nothing, and one that did not offer it is
/// not stored (anyone could otherwise tie any name to any courier). Another organization's
/// lookups never use it.
pub async fn remember_choice(
    conn: &mut PgConnection,
    typed: &Normalised,
    caller: &Caller,
    code: &str,
) -> Result<bool, sqlx::Error> {
    if typed.non_latin || typed.key.is_empty() {
        return Ok(false);
    }
    let offered = match match_courier(conn, typed, caller).await? {
        Match::Suggest(list) => list.iter().any(|s| s.code == code),
        _ => false,
    };
    if !offered {
        return Ok(false);
    }
    let stored = sqlx::query(
        "INSERT INTO provider_name_choices (organization_id, normalized, provider_id)
         SELECT $1, $2, p.id FROM providers p WHERE p.code = $3
         ON CONFLICT (COALESCE(organization_id, '00000000-0000-0000-0000-000000000000'::uuid),
                      normalized)
         DO UPDATE SET provider_id = EXCLUDED.provider_id, created_at = now()",
    )
    .bind(caller.organization_id)
    .bind(&typed.key)
    .bind(code)
    .execute(conn)
    .await?;
    Ok(stored.rows_affected() > 0)
}

/// A status's place when couriers are offered: live first, then being built, then the rest.
fn status_rank(status: &str) -> u8 {
    match status {
        "live" => 0,
        "building" => 1,
        _ => 2,
    }
}

fn match_among(typed: &Normalised, rows: &[Candidate]) -> Match {
    if typed.key.is_empty() && typed.full.is_empty() {
        return Match::Unknown;
    }
    let mut exact: Vec<&Candidate> = Vec::new();
    let mut chosen: Vec<&Candidate> = Vec::new();
    let mut weak: Vec<&Candidate> = Vec::new();
    let mut near: Vec<(usize, &Candidate)> = Vec::new();
    for row in rows {
        let code = normalise(&row.code);
        let name = normalise(&row.name);
        if typed.non_latin {
            // Only the whole name, every script included.
            if typed.full == name.full || typed.full == code.full {
                exact.push(row);
            }
            continue;
        }
        let strong = [&code.key, &name.key]
            .into_iter()
            .chain(row.aliases.iter())
            .any(|form| !form.is_empty() && (*form == typed.key || *form == typed.stripped))
            || (!name.stripped.is_empty() && name.stripped == typed.key)
            // The same name but for its legal form ("North Superfast Service" and "North
            // Superfast Service Limited").
            || (typed.core.len() >= 3 && typed.core == name.core);
        if strong {
            exact.push(row);
            continue;
        }
        if row.chosen.contains(&typed.key) {
            chosen.push(row);
            continue;
        }
        // A failed courier, one without online tracking or one somebody else added is never
        // offered on a near match: only its exact name finds it (2026-12-09: junk couriers
        // started by typos came first in the list).
        if !row.suggestible || !matches!(row.status.as_str(), "live" | "building") {
            continue;
        }
        // Both dropped a different generic word ("Blue Express", "Blue Cargo"): perhaps the
        // same courier, perhaps not. Asked, never picked.
        if typed.stripped != typed.key
            && name.stripped != name.key
            && typed.stripped == name.stripped
        {
            weak.push(row);
            continue;
        }
        let by_words = words_distance(&typed.words, &name.words);
        let by_letters = [&code.key, &name.key, &name.stripped, &name.core]
            .into_iter()
            .chain(row.aliases.iter())
            .filter_map(|form| {
                [&typed.key, &typed.core]
                    .into_iter()
                    .filter_map(|mine| squashed_distance(mine, form))
                    .min()
            })
            .min();
        if let Some(distance) = by_words.into_iter().chain(by_letters).min() {
            near.push((distance, row));
        }
    }
    let suggestion = |row: &&Candidate| Suggestion {
        code: row.code.clone(),
        name: row.name.clone(),
        status: row.status.clone(),
    };
    if exact.is_empty() && !chosen.is_empty() {
        // Only what the caller's organization picked before, and nothing named so exactly.
        exact = chosen;
    }
    match exact.len() {
        1 => Match::Known(exact[0].code.clone()),
        n if n > 1 => Match::Suggest(exact.iter().take(5).map(suggestion).collect()),
        _ if !weak.is_empty() => {
            weak.sort_by_key(|row| (status_rank(&row.status), row.code.clone()));
            Match::Suggest(weak.iter().take(5).map(suggestion).collect())
        }
        _ if !near.is_empty() => {
            near.sort_by_key(|(distance, row)| {
                (status_rank(&row.status), *distance, row.code.clone())
            });
            Match::Suggest(
                near.iter()
                    .take(3)
                    .map(|(_, row)| suggestion(row))
                    .collect(),
            )
        }
        _ => Match::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_admins_address_keeps_its_path_and_hides_its_query() {
        assert_eq!(
            split_url_keep_path("https://Live.SkyKing.co:8443/track/view?key=SECRET#frag"),
            Some((
                "https://live.skyking.co:8443/track/view".to_string(),
                "?key=SECRET#frag".to_string()
            ))
        );
        assert_eq!(
            split_url_keep_path("https://skyking.co"),
            Some(("https://skyking.co/".to_string(), String::new()))
        );
        assert_eq!(
            split_url_keep_path("https://skyking.co#x"),
            Some(("https://skyking.co/".to_string(), "#x".to_string()))
        );
        // Hostile: a user part, an internal host or no scheme gives nothing readable.
        for url in [
            "https://user:pw@skyking.co/t?k=1",
            "http://10.0.0.1/t?k=1",
            "skyking.co/t?k=1",
            "https://printer.local/?k=1",
        ] {
            assert_eq!(split_url_keep_path(url), None, "{url}");
        }
    }

    #[test]
    fn real_tracking_numbers_are_not_mistaken_for_keys() {
        for number in [
            "1Z999AA10123456784",
            "EZ123456789IN",
            "TBA123456789000",
            "9400111899223197428490",
            "JD014600006281234567",
            "GM605010231000012345",
            "ez123456789in",
            "1234567890123456789012345678901234",
            "DUMMY-OK-1",
            // Numbers with spaces and labels, typed in natural case (Phase 7).
            "Consignment No. 1234567890",
            "IND-67101 (LR) Booked at Chennai 2026",
            "AB 12/34#56",
        ] {
            assert!(!looks_like_key(number), "{number}");
        }
    }

    #[test]
    fn a_key_after_a_word_is_still_recognised() {
        for key in ["token Ab1Cd2Ef3Gh4Ij5Kl6Mn7Op8Qr9St0", "Bearer abcdef"] {
            assert!(looks_like_key(key), "{key}");
        }
    }

    #[test]
    fn keys_tokens_and_hashes_are_recognised() {
        for key in [
            "sk-live-0123456789abcdef",
            "sk_live_abc",
            "AKIAIOSFODNN7EXAMPLE",
            "ghp_abcdefghijklmnop",
            "Bearer abc",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJl",
            "0123456789abcdef0123456789abcdef01234567",
            "AbCdEfGhIjKlMnOpQrStUvWx12",
            "123e4567-e89b-12d3-a456-426614174000",
        ] {
            assert!(looks_like_key(key), "{key}");
        }
    }

    #[test]
    fn a_name_matches_in_any_spelling_and_a_look_alike_is_marked() {
        for name in ["SkyKing", "sky king", "SKY-KING", "Ｓｋｙ Ｋｉｎｇ"] {
            assert_eq!(normalise(name).key, "skyking", "{name}");
            assert!(!normalise(name).non_latin, "{name}");
        }
        assert_eq!(normalise("Sky King Courier").stripped, "skyking");
        assert_eq!(normalise("Express").stripped, "express");
        let look_alike = normalise("\u{0405}kyking");
        assert!(look_alike.non_latin);
        assert_eq!(look_alike.key, "kyking");
    }

    #[test]
    fn the_edit_distance_counts_a_swap_as_one() {
        assert_eq!(damerau("skyking", "skyking"), 0);
        assert_eq!(damerau("skykimg", "skyking"), 1);
        assert_eq!(damerau("skykign", "skyking"), 1);
        assert_eq!(damerau("zephyrcarg", "zephyrcargo"), 1);
        assert_eq!(damerau("", "abc"), 3);
    }

    fn candidate(code: &str, name: &str) -> Candidate {
        with_status(code, name, "live")
    }

    fn with_status(code: &str, name: &str, status: &str) -> Candidate {
        Candidate {
            code: code.into(),
            name: name.into(),
            status: status.into(),
            suggestible: true,
            aliases: Vec::new(),
            chosen: Vec::new(),
        }
    }

    fn offered(rows: &[Candidate], typed: &str) -> Vec<String> {
        match match_among(&normalise(typed), rows) {
            Match::Suggest(list) => list.into_iter().map(|s| s.code).collect(),
            Match::Known(code) => vec![format!("known:{code}")],
            Match::Unknown => Vec::new(),
        }
    }

    #[test]
    fn a_near_name_is_suggested_and_a_shared_generic_word_is_asked() {
        let rows = [
            candidate("skyking", "Sky King"),
            candidate("blueexpress", "Blue Express"),
        ];
        assert_eq!(
            match_among(&normalise("Sky King Courier"), &rows),
            Match::Known("skyking".into())
        );
        assert_eq!(
            match_among(&normalise("SkyKimg"), &rows),
            Match::Suggest(vec![Suggestion {
                code: "skyking".into(),
                name: "Sky King".into(),
                status: "live".into()
            }])
        );
        assert_eq!(offered(&rows, "Blue Cargo"), vec!["blueexpress"]);
        assert_eq!(
            match_among(&normalise("\u{0405}kyking"), &rows),
            Match::Unknown
        );
        assert_eq!(match_among(&normalise("Zebra"), &rows), Match::Unknown);
    }

    /// 2026-12-09: "Dumy Couer" started a new courier beside Dummy Courier, and "North
    /// Superfast Service" did not find "North Superfast Service Limited".
    #[test]
    fn names_are_compared_word_by_word_without_legal_or_generic_words() {
        let rows = [
            candidate("dummy", "Dummy Courier"),
            candidate("northsuperfast", "North Superfast Service Limited"),
            candidate("skyking", "Sky King"),
        ];
        assert_eq!(offered(&rows, "Dumy Couer"), vec!["dummy"]);
        assert_eq!(offered(&rows, "dummy courer"), vec!["dummy"]);
        assert_eq!(
            offered(&rows, "North Superfast Service"),
            vec!["known:northsuperfast"]
        );
        assert_eq!(
            offered(&rows, "North Superfast Service Pvt Ltd"),
            vec!["known:northsuperfast"]
        );
        // Joined and split words (the same letters are the same name), and a typo in one.
        assert_eq!(
            offered(&rows, "North Super Fast Service"),
            vec!["known:northsuperfast"]
        );
        assert_eq!(offered(&rows, "Nort Super Fast"), vec!["northsuperfast"]);
        assert_eq!(offered(&rows, "Nort Superfast"), vec!["northsuperfast"]);
        assert_eq!(offered(&rows, "Sky Kingg"), vec!["skyking"]);
        // Short names nearly the same by their share of letters; never a short word swapped.
        let short = [candidate("fedex", "FedEx"), candidate("dhl", "DHL")];
        assert_eq!(offered(&short, "Fedx"), vec!["fedex"]);
        assert!(offered(&short, "XYZ").is_empty());
        assert!(offered(&short, "UPS").is_empty());
        // A different courier is not offered.
        assert!(offered(&rows, "Southern Roadways").is_empty());
        assert!(offered(&rows, "Dumbo Carriers").is_empty());
    }

    #[test]
    fn junk_couriers_are_never_offered_and_live_ones_come_first() {
        let rows = [
            with_status("dumycouer", "Dumy Couer", "no_online_tracking"),
            with_status("dummyb", "Dummy Couriers", "building"),
            with_status("dummyf", "Dummy Courier Co", "failed"),
            candidate("dummy", "Dummy Courier"),
        ];
        assert_eq!(offered(&rows, "Dumy Courer"), vec!["dummy", "dummyb"]);
        // The exact name still finds a courier without online tracking (it joins it).
        assert_eq!(offered(&rows, "Dumy Couer"), vec!["known:dumycouer"]);
        // Somebody else's courier not live yet is found by its exact name only.
        let hidden = [Candidate {
            suggestible: false,
            ..with_status("zephyr", "Zephyr Cargo", "building")
        }];
        assert!(offered(&hidden, "Zephir Cargo").is_empty());
        assert_eq!(offered(&hidden, "Zephyr Cargo"), vec!["known:zephyr"]);
    }

    #[test]
    fn a_spelling_the_organization_picked_finds_its_courier_but_never_beats_a_name() {
        let rows = [
            Candidate {
                chosen: vec!["dumycouer".into()],
                ..candidate("dummy", "Dummy Courier")
            },
            candidate("skyking", "Sky King"),
        ];
        assert_eq!(offered(&rows, "Dumy Couer"), vec!["known:dummy"]);
        let hijack = [
            Candidate {
                chosen: vec!["skyking".into()],
                ..candidate("dummy", "Dummy Courier")
            },
            candidate("skyking", "Sky King"),
        ];
        assert_eq!(offered(&hijack, "Sky King"), vec!["known:skyking"]);
    }

    #[test]
    fn the_core_and_words_of_a_name() {
        let n = normalise("North Superfast Service Limited");
        assert_eq!(n.core, "northsuperfastservice");
        assert_eq!(n.words, vec!["north", "superfast"]);
        assert_eq!(normalise("Limited").core, "limited");
        assert_eq!(
            normalise("Express Courier").words,
            vec!["express", "courier"]
        );
    }

    #[test]
    fn a_link_keeps_only_scheme_and_host_readable() {
        assert_eq!(
            split_link("https://x.example/track?token=abc#f"),
            (Some("https://x.example/".into()), true)
        );
        assert_eq!(split_link("https://u:p@x.example/"), (None, true));
        assert_eq!(
            split_link("https://x.example/sk-live1234567890abcdefghij/"),
            (Some("https://x.example/".into()), true)
        );
        assert_eq!(split_link("http://127.0.0.1/"), (None, true));
        assert_eq!(
            split_link("https://X.Example:8443/t/ab123/"),
            (Some("https://x.example:8443/".into()), true)
        );
        // A short share token in the path (review of Phase 4): kept secret.
        for link in [
            "https://track.skyking.co/s/7f3a9c1e",
            "https://x.example/t/Xk9pQ2",
        ] {
            let (plain, secret) = split_link(link);
            assert!(secret, "{link}");
            assert!(!plain.unwrap().contains(['7', 'X']), "{link}");
        }
        assert_eq!(
            split_link("https://x.example/track"),
            (Some("https://x.example/".into()), true)
        );
        // Only the bare site is no secret.
        assert_eq!(
            split_link("https://x.example/"),
            (Some("https://x.example/".into()), false)
        );
        assert_eq!(
            split_link("https://x.example"),
            (Some("https://x.example/".into()), false)
        );
    }
}
