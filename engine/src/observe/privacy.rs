//! The deny-list scan that runs before any telemetry line or summary is written (DAF v3 13
//! principle 9: capture fails closed for secrets). A hit drops the line and leaves a
//! `privacy.redaction_blocked` event instead. The rules are the registry's `rule` values; the
//! cases every implementation must agree on are `privacy` in contracts/telemetry/v1/vectors.json.
//!
//! The rules look for shapes, not for known values: this system's own keys and worker tokens,
//! bearer tokens, JWTs, private keys, model and GitHub keys, email addresses and long digit runs
//! (account, phone and tracking numbers).

use serde_json::Value;

/// A rule that matched, by its registered id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    SystemKey,
    BearerToken,
    Jwt,
    PrivateKey,
    ProviderKey,
    Email,
    LongDigits,
}

impl Rule {
    pub fn id(self) -> &'static str {
        match self {
            Rule::SystemKey => "system_key",
            Rule::BearerToken => "bearer_token",
            Rule::Jwt => "jwt",
            Rule::PrivateKey => "private_key",
            Rule::ProviderKey => "provider_key",
            Rule::Email => "email",
            Rule::LongDigits => "long_digits",
        }
    }
}

/// The first rule `text` breaks, if any.
pub fn scan(text: &str) -> Option<Rule> {
    let b = text.as_bytes();
    if system_key(b) {
        Some(Rule::SystemKey)
    } else if private_key(text) {
        Some(Rule::PrivateKey)
    } else if jwt(b) {
        Some(Rule::Jwt)
    } else if bearer(b) {
        Some(Rule::BearerToken)
    } else if provider_key(b) {
        Some(Rule::ProviderKey)
    } else if email(b) {
        Some(Rule::Email)
    } else if long_digits(b) {
        Some(Rule::LongDigits)
    } else {
        None
    }
}

/// A value that is wholly an id the system made: a UUID, a digest (`sha256:` and 12 or 64 hex)
/// or a timestamp. Never free text, so never scanned: random hex and ids can hold nine digits
/// in a row, which would read as a secret (and block summaries and events by chance).
pub fn structural(s: &str) -> bool {
    use super::registry::{is_digest, is_timestamp, is_uuid};
    is_uuid(s)
        || is_digest(s)
        || is_timestamp(s)
        || s.strip_prefix("sha256:")
            .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(is_lower_hex))
        // A person named by their id (`approvedBy`): a random id can hold nine digits in a row
        // (about one in twenty), which dropped every line that person approved.
        || s.strip_prefix("principal:").is_some_and(is_uuid)
        // A handoff key (`<run id>:<attempt>:lookup`, a run summary's handoffKeys).
        || s.strip_suffix(":lookup")
            .and_then(|rest| rest.rsplit_once(':'))
            .is_some_and(|(run, attempt)| {
                is_uuid(run)
                    && !attempt.is_empty()
                    && attempt.len() <= 4
                    && attempt.bytes().all(|b| b.is_ascii_digit())
            })
}

/// Scans every key and string of a JSON value, but [`structural`] ids; returns the rule and
/// the path of the first hit (`data.args.run`). A key is scanned too: a field name can carry a
/// value.
pub fn scan_value(value: &Value, path: &str) -> Option<(Rule, String)> {
    match value {
        Value::String(s) if structural(s) => None,
        Value::String(s) => scan(s).map(|rule| (rule, path.to_string())),
        Value::Array(items) => items.iter().find_map(|item| scan_value(item, path)),
        Value::Object(map) => map.iter().find_map(|(key, item)| {
            let here = format!("{path}.{key}");
            scan(key)
                .map(|rule| (rule, path.to_string()))
                .or_else(|| scan_value(item, &here))
        }),
        _ => None,
    }
}

fn is_lower_hex(c: u8) -> bool {
    c.is_ascii_digit() || (b'a'..=b'f').contains(&c)
}

fn run_len(b: &[u8], from: usize, test: impl Fn(u8) -> bool) -> usize {
    b[from.min(b.len())..]
        .iter()
        .take_while(|&&c| test(c))
        .count()
}

/// `c[a-z]{2}_[0-9a-f]{12}_[0-9a-f]{64}`: an API key (ctk_) or worker token (cwt_).
fn system_key(b: &[u8]) -> bool {
    const LEN: usize = 3 + 1 + 12 + 1 + 64;
    (0..b.len().saturating_sub(LEN - 1)).any(|i| {
        let w = &b[i..i + LEN];
        w[0] == b'c'
            && w[1].is_ascii_lowercase()
            && w[2].is_ascii_lowercase()
            && w[3] == b'_'
            && w[4..16].iter().all(|&c| is_lower_hex(c))
            && w[16] == b'_'
            && w[17..].iter().all(|&c| is_lower_hex(c))
    })
}

/// `bearer` (any case), white space, then at least 8 non-space characters.
fn bearer(b: &[u8]) -> bool {
    (0..b.len()).any(|i| {
        b.len() - i >= 6 && b[i..i + 6].eq_ignore_ascii_case(b"bearer") && {
            let spaces = run_len(b, i + 6, |c| c.is_ascii_whitespace());
            spaces > 0 && run_len(b, i + 6 + spaces, |c| !c.is_ascii_whitespace()) >= 8
        }
    })
}

fn base64url(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'-' || c == b'_'
}

/// `eyJ` + 8 or more base64url + `.` + 8 or more base64url + `.`: a JSON Web Token.
fn jwt(b: &[u8]) -> bool {
    (0..b.len()).any(|i| {
        b[i..].starts_with(b"eyJ") && {
            let first = 3 + run_len(b, i + 3, base64url);
            let j = i + first;
            first >= 3 + 8
                && b.get(j) == Some(&b'.')
                && run_len(b, j + 1, base64url) >= 8
                && b.get(j + 1 + run_len(b, j + 1, base64url)) == Some(&b'.')
        }
    })
}

/// `-----BEGIN [A-Z ]*PRIVATE KEY-----`
fn private_key(text: &str) -> bool {
    text.match_indices("-----BEGIN ").any(|(i, m)| {
        let rest = &text[i + m.len()..];
        rest.find("PRIVATE KEY-----").is_some_and(|end| {
            rest[..end]
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c == b' ')
        })
    })
}

/// A model or GitHub key: `sk-` + 16 or more of `[A-Za-z0-9_-]`; `gh[pousr]_` + 20 or more
/// alphanumerics; `github_pat_` + 20 or more of `[A-Za-z0-9_]`. Each only at a word start, so
/// `task-...` is not a key.
fn provider_key(b: &[u8]) -> bool {
    (0..b.len()).any(|i| {
        if i > 0 && b[i - 1].is_ascii_alphanumeric() {
            return false;
        }
        let rest = &b[i..];
        (rest.starts_with(b"sk-") && run_len(b, i + 3, base64url) >= 16)
            || (rest.len() >= 4
                && rest.starts_with(b"gh")
                && b"pousr".contains(&rest[2])
                && rest[3] == b'_'
                && run_len(b, i + 4, |c| c.is_ascii_alphanumeric()) >= 20)
            || (rest.starts_with(b"github_pat_")
                && run_len(b, i + 11, |c| c.is_ascii_alphanumeric() || c == b'_') >= 20)
    })
}

/// `[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}`
fn email(b: &[u8]) -> bool {
    let local = |c: u8| c.is_ascii_alphanumeric() || b"._%+-".contains(&c);
    let domain = |c: u8| c.is_ascii_alphanumeric() || c == b'.' || c == b'-';
    (0..b.len()).any(|at| {
        if b[at] != b'@' || at == 0 || !local(b[at - 1]) {
            return false;
        }
        let tail = &b[at + 1..at + 1 + run_len(b, at + 1, domain)];
        // Some dot in the domain run followed by two or more letters (the regex backtracks
        // to any such dot, not only the last one).
        tail.iter().enumerate().any(|(dot, &c)| {
            c == b'.' && dot > 0 && run_len(tail, dot + 1, |x| x.is_ascii_alphabetic()) >= 2
        })
    })
}

/// Nine or more digits in a row.
fn long_digits(b: &[u8]) -> bool {
    let mut run = 0;
    for &c in b {
        run = if c.is_ascii_digit() { run + 1 } else { 0 };
        if run >= 9 {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_principal_id_is_never_read_as_a_number() {
        let owner = "principal:01a26d67-8007-730f-9834-852012345678";
        assert!(scan_value(&json!({"approvedBy": owner}), "data").is_none());
        // Only an id: anything else after the prefix is scanned as before.
        assert!(scan_value(&json!({"approvedBy": "principal:123456789"}), "data").is_some());
    }

    #[test]
    fn a_handoff_key_is_never_read_as_a_number() {
        let key = "01a26d67-8007-730f-9834-852012345678:2:lookup";
        assert!(scan_value(&json!({"handoffKeys": [key]}), "data").is_none());
        assert!(scan_value(&json!({"k": "123456789:2:lookup"}), "data").is_some());
        assert!(
            scan_value(
                &json!({"k": "01a26d67-8007-730f-9834-852012345678:123456789:lookup"}),
                "data"
            )
            .is_some()
        );
    }

    #[test]
    fn values_and_keys_are_scanned_with_their_path() {
        let data = json!({"preset": "run", "args": {"run": "person@example.com"}});
        assert_eq!(
            scan_value(&data, "data"),
            Some((Rule::Email, "data.args.run".into()))
        );
        let key = json!({"987654321": "x"});
        assert_eq!(
            scan_value(&key, "data"),
            Some((Rule::LongDigits, "data".into()))
        );
        assert_eq!(
            scan_value(&json!({"n": 987654321}), "data"),
            None,
            "numbers are not text"
        );
        // Ids the system made are not scanned, whatever digits they hold.
        let long_hash = format!("sha256:{}", "0".repeat(64));
        for id in [
            "sha256:012345678901",
            "01234567-8901-7234-8567-890123456789",
            "2026-12-10T09:00:01.123456789Z",
            long_hash.as_str(),
        ] {
            assert_eq!(scan_value(&json!({ "id": id }), "data"), None, "{id}");
        }
        // But one with something around it is text.
        assert!(scan_value(&json!({"id": "x sha256:012345678901"}), "data").is_some());
    }

    #[test]
    fn edge_shapes() {
        assert_eq!(scan("x@y.co"), Some(Rule::Email));
        assert_eq!(scan("x@y.c"), None);
        assert_eq!(
            scan("x@a.bc.1"),
            Some(Rule::Email),
            "backtracks to an earlier dot"
        );
        assert_eq!(scan("@example.com"), None);
        assert_eq!(scan("task-abcdefghijklmnopqrst"), None);
        assert_eq!(scan("a sk-abcdefghijklmnopq"), Some(Rule::ProviderKey));
        assert_eq!(scan("BEARER\tabcdefgh"), Some(Rule::BearerToken));
        assert_eq!(scan("-----BEGIN x PRIVATE KEY-----"), None);
        assert_eq!(scan("ünïcödé 12345678"), None);
    }
}
