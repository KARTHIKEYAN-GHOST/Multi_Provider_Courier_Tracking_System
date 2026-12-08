//! The registrable domain of a host, from the public suffix list (Phase 4).
//!
//! A courier's approved site opens its whole registrable domain to the AI's requests that
//! carry no secret (`live.skyking.co` approved: `skyking.co` and every host under it). That
//! domain must be one a company registered, never a public suffix (`co.in`, `vercel.app`)
//! that strangers register under, so it is read from the public suffix list, not guessed.
//!
//! The AI service has the same code in `courier-ai-repair/ai_repair/psl.py`; both read the
//! same two files in `courier-contracts` and must answer every vector of `psl_vectors.json`
//! identically (`tests/psl_vectors.rs`). Only ASCII rules are used: a host with a punycode
//! label (`xn--`) has no registrable domain here at all, because look-alike names are
//! written that way.

use std::collections::HashSet;
use std::sync::LazyLock;

const LIST: &str = include_str!("../../../courier-contracts/public_suffix_list.dat");
const DENYLIST: &str = include_str!("../../../courier-contracts/hosting_denylist.txt");
const PASTE_LIST: &str = include_str!("../../../courier-contracts/paste_denylist.txt");

struct Rules {
    normal: HashSet<&'static str>,
    /// `*.kawasaki.jp` is kept as `kawasaki.jp`: any one label under it is a suffix.
    wildcard: HashSet<&'static str>,
    /// `!city.kawasaki.jp` is kept as `city.kawasaki.jp`: not a suffix after all.
    exception: HashSet<&'static str>,
    denylist: Vec<&'static str>,
    /// Paste sites and file-sharing hosts (Phase 6): never a courier's page.
    paste: Vec<&'static str>,
}

static RULES: LazyLock<Rules> = LazyLock::new(|| {
    let mut rules = Rules {
        normal: HashSet::new(),
        wildcard: HashSet::new(),
        exception: HashSet::new(),
        denylist: Vec::new(),
        paste: Vec::new(),
    };
    for line in LIST.lines() {
        let rule = line.split_whitespace().next().unwrap_or("");
        // Unicode rules are skipped: a host is ASCII here, and punycode hosts get no answer.
        // The list is written in lower case, so the rules are used as they are.
        if rule.is_empty() || rule.starts_with("//") || !rule.is_ascii() {
            continue;
        }
        if let Some(rest) = rule.strip_prefix('!') {
            rules.exception.insert(rest);
        } else if let Some(rest) = rule.strip_prefix("*.") {
            rules.wildcard.insert(rest);
        } else {
            rules.normal.insert(rule);
        }
    }
    for (list, entries) in [
        (DENYLIST, &mut rules.denylist),
        (PASTE_LIST, &mut rules.paste),
    ] {
        for line in list.lines() {
            let entry = line.split('#').next().unwrap_or("").trim();
            if !entry.is_empty() {
                entries.push(entry);
            }
        }
    }
    rules
});

/// The labels of a usable host name, or None: lower case, one trailing dot dropped, every
/// label made of letters, digits and dashes, no IP address, no punycode and no local name.
fn labels(host: &str) -> Option<Vec<String>> {
    let host = host.to_ascii_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    if host.is_empty()
        || host.len() > 253
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok()
    {
        return None;
    }
    let labels: Vec<String> = host.split('.').map(str::to_owned).collect();
    let label_ok = |l: &String| {
        (1..=63).contains(&l.len())
            && l.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if !labels.iter().all(label_ok) || labels.iter().any(|l| l.starts_with("xn--")) {
        return None;
    }
    if host == "localhost"
        || [".local", ".internal", ".localhost"]
            .iter()
            .any(|s| host.ends_with(s))
    {
        return None;
    }
    Some(labels)
}

/// How many labels at the end of the host form its public suffix.
fn suffix_length(labels: &[String]) -> usize {
    let rules = &*RULES;
    let count = labels.len();
    // An exception wins over every other rule; it makes its parent the suffix.
    for start in 0..count {
        if rules.exception.contains(labels[start..].join(".").as_str()) {
            return count - start - 1;
        }
    }
    // Otherwise the longest rule that matches: the first one found from the left.
    for start in 0..count {
        if rules.normal.contains(labels[start..].join(".").as_str()) {
            return count - start;
        }
        if start + 1 < count
            && rules
                .wildcard
                .contains(labels[start + 1..].join(".").as_str())
        {
            return count - start;
        }
    }
    // The default rule "*": the last label is the suffix.
    1
}

/// The public suffix a host is under (`co.in` for `www.acme.co.in`), or None when the host
/// is not a usable name.
pub fn public_suffix(host: &str) -> Option<String> {
    let labels = labels(host)?;
    let length = suffix_length(&labels);
    Some(labels[labels.len() - length..].join("."))
}

/// The domain a host was registered as: the public suffix and one label more
/// (`live.skyking.co` -> `skyking.co`). None when the host is itself a public suffix, an IP
/// address, a local or punycode name, or no valid name.
pub fn registrable(host: &str) -> Option<String> {
    let labels = labels(host)?;
    let length = suffix_length(&labels);
    (length < labels.len()).then(|| labels[labels.len() - length - 1..].join("."))
}

/// Whether a domain is shared hosting, a CDN or a big platform: never a courier's own.
pub fn on_denylist(domain: &str) -> bool {
    RULES.denylist.iter().any(|entry| {
        domain == *entry
            || domain
                .strip_suffix(entry)
                .is_some_and(|rest| rest.ends_with('.'))
    })
}

/// Whether a host is a paste site or a file-sharing host, or under one (Phase 6): anyone can
/// put anything there, instructions written for the AI too. A user's link there is refused, and
/// the AI may never ask for such a host. A host that is no usable name counts as one (fails
/// closed).
pub fn paste_or_file_host(host: &str) -> bool {
    let Some(labels) = labels(host) else {
        return true;
    };
    let host = labels.join(".");
    RULES.paste.iter().any(|entry| {
        host == *entry
            || host
                .strip_suffix(entry)
                .is_some_and(|rest| rest.ends_with('.'))
    })
}

/// Whether a domain may be a courier's whole reach: exactly a registrable domain (no
/// subdomain, no suffix), not shared hosting, and a public name.
pub fn acceptable_domain(domain: &str) -> bool {
    registrable(domain).as_deref() == Some(domain)
        && !on_denylist(domain)
        && super::onboarding::public_host(domain)
}

/// The domain a courier's approved host opens, when it may open one: the host's registrable
/// domain if that is acceptable, otherwise None (only the exact host is reached).
pub fn domain_for_host(host: &str) -> Option<String> {
    registrable(host).filter(|d| acceptable_domain(d))
}

/// Whether `host` is `domain` or a host under it (whole labels only: `evilskyking.co` is not
/// under `skyking.co`).
pub fn under(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|rest| rest.ends_with('.') && rest.len() > 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wildcard_and_its_exception_are_both_read() {
        assert_eq!(
            registrable("a.b.kawasaki.jp").as_deref(),
            Some("a.b.kawasaki.jp")
        );
        assert_eq!(registrable("b.kawasaki.jp"), None);
        assert_eq!(
            registrable("www.city.kawasaki.jp").as_deref(),
            Some("city.kawasaki.jp")
        );
    }

    #[test]
    fn shared_hosting_is_never_an_acceptable_domain() {
        assert!(!acceptable_domain("acme.vercel.app"));
        assert!(!acceptable_domain("foo.wixsite.com"));
        assert!(!acceptable_domain("google.com"));
        assert!(acceptable_domain("skyking.co"));
        // Only a registrable domain itself: never a public suffix, nor a host under a domain.
        assert!(!acceptable_domain("co.uk"));
        assert!(!acceptable_domain("com"));
        assert!(!acceptable_domain("track.skyking.co"));
        // A name that merely ends in the same letters is not under the denylisted one.
        assert!(!on_denylist("notgoogle.com"));
    }

    #[test]
    fn a_host_is_under_a_domain_by_whole_labels_only() {
        assert!(under("live.skyking.co", "skyking.co"));
        assert!(under("skyking.co", "skyking.co"));
        assert!(!under("evilskyking.co", "skyking.co"));
        assert!(!under("skyking.co.evil.com", "skyking.co"));
        assert!(!under(".skyking.co", "skyking.co"));
    }
}
