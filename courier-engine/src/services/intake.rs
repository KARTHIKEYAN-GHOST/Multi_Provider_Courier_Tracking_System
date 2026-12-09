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
}

const GENERIC_WORDS: [&str; 8] = [
    "couriers",
    "courier",
    "express",
    "logistics",
    "cargo",
    "parcel",
    "delivery",
    "shipping",
];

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
    let stripped = GENERIC_WORDS
        .iter()
        .find_map(|word| key.strip_suffix(word).filter(|rest| !rest.is_empty()))
        .unwrap_or(&key)
        .to_string();
    Normalised {
        key,
        stripped,
        non_latin,
        full,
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

/// What a typed courier name matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Match {
    /// Exactly one courier: its code.
    Known(String),
    /// Several, or only near ones: (code, name), for the caller to pick from.
    Suggest(Vec<(String, String)>),
    Unknown,
}

#[derive(sqlx::FromRow)]
struct Candidate {
    code: String,
    name: String,
    aliases: Vec<String>,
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
        "SELECT p.code, p.name,
                COALESCE(array_agg(a.normalized) FILTER (WHERE a.normalized IS NOT NULL), '{}')
                    AS aliases
           FROM providers p
           LEFT JOIN provider_aliases a ON a.provider_id = p.id
          WHERE p.enabled
            AND ($2 OR p.status = 'live' OR p.added_by_organization IS NULL
                 OR p.added_by_organization = $1)
          GROUP BY p.id, p.code, p.name
          ORDER BY p.code",
    )
    .bind(caller.organization_id)
    .bind(caller.is_admin())
    .fetch_all(conn)
    .await?;
    Ok(match_among(typed, &rows))
}

fn match_among(typed: &Normalised, rows: &[Candidate]) -> Match {
    if typed.key.is_empty() && typed.full.is_empty() {
        return Match::Unknown;
    }
    let mut exact: Vec<&Candidate> = Vec::new();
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
            || (!name.stripped.is_empty() && name.stripped == typed.key);
        if strong {
            exact.push(row);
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
        let limit = match typed.key.len() {
            n if n >= 10 => 2,
            n if n >= 6 => 1,
            _ => 0,
        };
        if limit > 0 {
            let distance = [&code.key, &name.key, &name.stripped]
                .into_iter()
                .chain(row.aliases.iter())
                .filter(|form| !form.is_empty())
                .map(|form| damerau(&typed.key, form))
                .min()
                .unwrap_or(usize::MAX);
            if distance <= limit {
                near.push((distance, row));
            }
        }
    }
    let pair = |row: &&Candidate| (row.code.clone(), row.name.clone());
    match exact.len() {
        1 => Match::Known(exact[0].code.clone()),
        n if n > 1 => Match::Suggest(exact.iter().take(5).map(pair).collect()),
        _ if !weak.is_empty() => Match::Suggest(weak.iter().take(5).map(pair).collect()),
        _ if !near.is_empty() => {
            near.sort_by_key(|(distance, row)| (*distance, row.code.clone()));
            Match::Suggest(near.iter().take(3).map(|(_, row)| pair(row)).collect())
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
        Candidate {
            code: code.into(),
            name: name.into(),
            aliases: Vec::new(),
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
            Match::Suggest(vec![("skyking".into(), "Sky King".into())])
        );
        assert_eq!(
            match_among(&normalise("Blue Cargo"), &rows),
            Match::Suggest(vec![("blueexpress".into(), "Blue Express".into())])
        );
        assert_eq!(
            match_among(&normalise("\u{0405}kyking"), &rows),
            Match::Unknown
        );
        assert_eq!(match_among(&normalise("Zebra"), &rows), Match::Unknown);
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
