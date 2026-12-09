//! Text from users, couriers or the AI shown on an administrator's terminal (bug fixes 6c).
//!
//! A control character (ESC above all) in a login's label, a courier's name or a repair's
//! summary could move the cursor, rewrite lines or retitle the terminal when an admin command
//! lists it; a text-direction mark makes it read other than it is.

/// A character that must not reach a terminal: a control character, or one that changes the
/// direction text is shown in (U+202A to U+202E, U+2066 to U+2069, U+200E, U+200F, U+061C).
pub fn unsafe_to_show(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}')
}

/// `text` without the characters that must not reach a terminal.
pub fn shown(text: &str) -> String {
    text.chars().filter(|&c| !unsafe_to_show(c)).collect()
}

/// Personal data in a courier's text (Phase 9, A15): phone numbers, e-mail addresses, one-time
/// codes and the name after "delivered to" / "received by" are replaced by `[phone]`, `[email]`,
/// `OTP [code]` and `[name]`. A courier's event is shared by every organization tracking the
/// same public shipment: a stranger's phone number or name must not reach them.
///
/// `keep` is the shipment's own tracking number: a 10-digit AWB shaped like a mobile number is
/// not a phone number. The scanner is hand-written (the Engine has no regex crate): every pass
/// walks the text once and looks back or ahead by a bounded amount, so a long text costs linear
/// time. Words that name a role, not a person ("Delivered to SELF", "Received by security"),
/// are kept.
pub fn mask_personal<'a>(text: &'a str, keep: Option<&str>) -> std::borrow::Cow<'a, str> {
    let mut current = std::borrow::Cow::Borrowed(text);
    if let Some(next) = mask_emails(&current) {
        current = std::borrow::Cow::Owned(next);
    }
    let keep_digits: Option<String> = keep
        .map(|k| {
            fold_digits(k)
                .as_deref()
                .unwrap_or(k)
                .chars()
                .filter(char::is_ascii_digit)
                .collect::<String>()
        })
        .filter(|d| d.len() >= 6);
    // Digits of other scripts ("९८७६५४३२१०") and fullwidth ones are digits too: codes and phone
    // numbers are looked for in them as in ASCII (review of Phase 9). The folded text is kept
    // only when something was masked in it.
    let folded = fold_digits(&current);
    let base = folded.as_deref().unwrap_or(&current);
    let coded = mask_codes(base);
    let phoned = mask_phones(coded.as_deref().unwrap_or(base), keep_digits.as_deref());
    if let Some(next) = phoned.or(coded) {
        current = std::borrow::Cow::Owned(next);
    }
    if let Some(next) = mask_names(&current) {
        current = std::borrow::Cow::Owned(next);
    }
    current
}

/// `text` with every decimal digit of another script (Devanagari, Bengali, Tamil, Arabic, ...)
/// and every fullwidth digit as its ASCII digit, or None when it has none.
fn fold_digits(text: &str) -> Option<String> {
    let fold = |c: char| {
        if ('\u{FF10}'..='\u{FF19}').contains(&c) {
            char::from(b'0' + (c as u32 - 0xFF10) as u8)
        } else if c.is_ascii() {
            c
        } else {
            let folded = crate::domain::tracking_number::fold(c);
            if folded.is_ascii_digit() { folded } else { c }
        }
    };
    text.chars()
        .any(|c| !c.is_ascii() && fold(c).is_ascii_digit())
        .then(|| text.chars().map(fold).collect())
}

/// A byte that continues a word: an ASCII letter or digit, or part of a non-ASCII character.
fn word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c >= 0x80
}

fn mask_emails(s: &str) -> Option<String> {
    if !s.contains('@') {
        return None;
    }
    let b = s.as_bytes();
    let local = |c: u8| c.is_ascii_alphanumeric() || b"._%+-".contains(&c);
    let domain = |c: u8| c.is_ascii_alphanumeric() || c == b'.' || c == b'-';
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'@' {
            // At most 64 characters back and 253 ahead: bounded per "@", and a run is never
            // read twice (the next "@" starts after this one).
            let mut start = i;
            while start > copied && i - start < 64 && local(b[start - 1]) {
                start -= 1;
            }
            let mut end = i + 1;
            while end < b.len() && end - i <= 253 && domain(b[end]) {
                end += 1;
            }
            while end > i + 1 && matches!(b[end - 1], b'.' | b'-') {
                end -= 1;
            }
            let host = &s[i + 1..end];
            let tld_ok = host.rsplit_once('.').is_some_and(|(name, tld)| {
                !name.is_empty() && tld.len() >= 2 && tld.bytes().all(|c| c.is_ascii_alphabetic())
            });
            if start < i && tld_ok {
                out.push_str(&s[copied..start]);
                out.push_str("[email]");
                copied = end;
                i = end;
                continue;
            }
        }
        i += 1;
    }
    (copied > 0).then(|| {
        out.push_str(&s[copied..]);
        out
    })
}

/// The ASCII word starting at `i` (letters only), lower case, if `i` starts a word.
fn ascii_word_at(b: &[u8], i: usize) -> Option<(String, usize)> {
    if !b[i].is_ascii_alphabetic() || (i > 0 && word_byte(b[i - 1])) {
        return None;
    }
    let mut end = i;
    while end < b.len() && end - i < 16 && b[end].is_ascii_alphabetic() {
        end += 1;
    }
    if end < b.len() && word_byte(b[end]) {
        return None;
    }
    Some((
        String::from_utf8_lossy(&b[i..end]).to_ascii_lowercase(),
        end,
    ))
}

/// "OTP 482913", "PIN: 4821", "code - 99812": the word, up to 3 separators, 4 to 8 digits.
fn mask_codes(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    let mut previous_word = String::new();
    let mut i = 0;
    while i < b.len() {
        let Some((word, end)) = ascii_word_at(b, i) else {
            i += 1;
            continue;
        };
        // A pin code or postal code is a place, not a secret; so is "PIN 600001", the way an
        // Indian postal PIN is written (six digits, never starting with 0), unless the words
        // before say it is a one-time PIN (review of Phase 9).
        let place_code =
            word == "code" && matches!(previous_word.as_str(), "pin" | "postal" | "zip");
        let postal_pin = word == "pin"
            && !matches!(
                previous_word.as_str(),
                "otp" | "delivery" | "verification" | "secret" | "security" | "time" | "your"
            )
            && postal_pin_after(b, end);
        if matches!(word.as_str(), "otp" | "pin" | "code") && !place_code && !postal_pin {
            let mut j = end;
            while j < b.len() && j - end < 3 && !word_byte(b[j]) && b[j] != b'\n' {
                j += 1;
            }
            let digits_start = j;
            while j < b.len() && j - digits_start <= 8 && b[j].is_ascii_digit() {
                j += 1;
            }
            let digits = j - digits_start;
            if (4..=8).contains(&digits) && (j == b.len() || !word_byte(b[j])) {
                out.push_str(&s[copied..i]);
                out.push_str("OTP [code]");
                copied = j;
                i = j;
                previous_word.clear();
                continue;
            }
        }
        previous_word = word;
        i = end;
    }
    (copied > 0).then(|| {
        out.push_str(&s[copied..]);
        out
    })
}

/// Whether "pin" ending at `end` is followed (after up to 3 separators) by exactly six digits
/// not starting with 0: an Indian postal PIN code.
fn postal_pin_after(b: &[u8], end: usize) -> bool {
    let mut j = end;
    while j < b.len() && j - end < 3 && !word_byte(b[j]) && b[j] != b'\n' {
        j += 1;
    }
    let start = j;
    while j < b.len() && b[j].is_ascii_digit() {
        j += 1;
    }
    j - start == 6 && b[start] != b'0' && (j == b.len() || !word_byte(b[j]))
}

/// Whether a run of digits (separators removed) is a phone number: with a country code ("+"
/// and 7 to 17 digits), an Indian mobile number (10 digits from 6 to 9, or with 0 or 91 before
/// it), or a landline written with a separator after its 0 or 91 and STD code.
fn phone_digits(d: &[u8], plus: bool, separated: bool) -> bool {
    let mobile = |c: u8| (b'6'..=b'9').contains(&c);
    if plus {
        return (7..=17).contains(&d.len());
    }
    match d.len() {
        10 => mobile(d[0]),
        11 => d[0] == b'0' && (mobile(d[1]) || separated),
        12 => d.starts_with(b"91") && (mobile(d[2]) || separated),
        _ => false,
    }
}

fn mask_phones(s: &str, keep: Option<&str>) -> Option<String> {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    let mut i = 0;
    while i < b.len() {
        let plus = b[i] == b'+' && b.get(i + 1).is_some_and(u8::is_ascii_digit);
        let starts = (plus || b[i].is_ascii_digit())
            && (i == 0 || !(word_byte(b[i - 1]) || b[i - 1] == b'+'));
        if !starts {
            i += 1;
            continue;
        }
        // The group: digits with up to three separators between them (spaces, dashes, dots,
        // brackets: "98765.43210", "+91 (98765) 43210", "98765  43210"). Each separator-free
        // run is remembered, so "600001 9876543210" still finds the phone number in it.
        let mut j = if plus { i + 1 } else { i };
        let mut digits: Vec<u8> = Vec::new();
        let mut runs: Vec<(usize, usize, usize, usize)> = Vec::new(); // bytes start..end, digits start..end
        let mut run_start = i;
        let mut run_digits = 0;
        loop {
            while j < b.len() && b[j].is_ascii_digit() {
                digits.push(b[j]);
                j += 1;
            }
            runs.push((run_start, j, run_digits, digits.len()));
            let separator = |c: u8| matches!(c, b' ' | b'-' | b'.' | b'(' | b')');
            let mut k = j;
            while k < b.len() && k - j < 3 && separator(b[k]) {
                k += 1;
            }
            if k > j && k < b.len() && b[k].is_ascii_digit() {
                j = k;
                run_start = j;
                run_digits = digits.len();
            } else {
                break;
            }
        }
        if j < b.len() && word_byte(b[j]) {
            // Part of a word ("12345ABC"): not a phone number.
            i = j;
            continue;
        }
        let kept = |d: &[u8]| keep.is_some_and(|k| k.as_bytes() == d);
        let mut spans: Vec<(usize, usize)> = Vec::new();
        if phone_digits(&digits, plus, runs.len() > 1) && !kept(&digits) {
            spans.push((i, j));
        } else {
            for (k, &(start, end, d0, d1)) in runs.iter().enumerate() {
                let run = &digits[d0..d1];
                if phone_digits(run, plus && k == 0, false) && !kept(run) {
                    spans.push((start, end));
                }
            }
        }
        for (start, end) in spans {
            out.push_str(&s[copied..start]);
            out.push_str("[phone]");
            copied = end;
        }
        i = j.max(i + 1);
    }
    (copied > 0).then(|| {
        out.push_str(&s[copied..]);
        out
    })
}

/// Phrases after which a courier writes the person who took the parcel, longest first.
const NAME_MARKERS: [&str; 8] = [
    "handed over to",
    "delivered to",
    "received by",
    "signed by",
    "handed to",
    "consignee",
    "recipient",
    "receiver",
];

/// Words after a marker that are a role or a joining word, not a person: the name ends there.
const NOT_A_NAME: [&str; 28] = [
    "the",
    "customer",
    "consignee",
    "self",
    "security",
    "reception",
    "neighbour",
    "neighbor",
    "guard",
    "office",
    "branch",
    "hub",
    "at",
    "on",
    "in",
    "from",
    "via",
    "and",
    "for",
    "with",
    "near",
    "by",
    "to",
    "is",
    "was",
    "a",
    "an",
    "of",
];

fn mask_names(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_alphabetic() || (i > 0 && word_byte(b[i - 1])) {
            i += 1;
            continue;
        }
        let marker = NAME_MARKERS.iter().find(|m| {
            let m = m.as_bytes();
            b.len() >= i + m.len()
                && b[i..i + m.len()].eq_ignore_ascii_case(m)
                && b.get(i + m.len()).is_none_or(|&c| !word_byte(c))
        });
        let Some(marker) = marker else {
            i += 1;
            continue;
        };
        let mut j = i + marker.len();
        // "Consignee name: ..." is the same marker.
        if b.len() >= j + 5
            && b[j] == b' '
            && b[j + 1..j + 5].eq_ignore_ascii_case(b"name")
            && b.get(j + 5).is_none_or(|&c| !word_byte(c))
        {
            j += 5;
        }
        let mut k = j;
        while k < b.len() && k - j < 4 && matches!(b[k], b' ' | b'\t' | b':' | b'-') {
            k += 1;
        }
        // Up to four words that start with a letter, joined by single spaces.
        let (mut first, mut last) = (None, k);
        let mut taken = 0;
        let mut w = k;
        while taken < 4 && w < b.len() {
            let rest = &s[w..];
            let Some(c) = rest.chars().next() else { break };
            if !c.is_alphabetic() {
                break;
            }
            let len: usize = rest
                .char_indices()
                .take_while(|&(n, c)| n < 64 && (c.is_alphabetic() || c == '.' || c == '\''))
                .map(|(_, c)| c.len_utf8())
                .sum();
            let end = w + len;
            if end < b.len() && word_byte(b[end]) {
                break; // a word with digits in it: a code, not a name
            }
            let word = s[w..end].trim_end_matches('.').to_lowercase();
            if NOT_A_NAME.contains(&word.as_str()) {
                break;
            }
            first.get_or_insert(w);
            last = end;
            taken += 1;
            if end + 1 < b.len() && b[end] == b' ' && b[end + 1] != b' ' {
                w = end + 1;
            } else {
                break;
            }
        }
        match first {
            Some(start) => {
                out.push_str(&s[copied..start]);
                out.push_str("[name]");
                copied = last;
                i = last.max(i + 1);
            }
            None => i = j.max(i + 1),
        }
    }
    (copied > 0).then(|| {
        out.push_str(&s[copied..]);
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_and_direction_marks_are_left_out() {
        assert_eq!(shown("a\u{1b}]0;owned\u{7}b"), "a]0;ownedb");
        assert_eq!(shown("x\u{202E}gnp.exe\r\ny\u{9b}"), "xgnp.exey");
        assert_eq!(shown("Ünïcödé label ✓"), "Ünïcödé label ✓");
    }

    fn masked(text: &str) -> String {
        mask_personal(text, None).into_owned()
    }

    #[test]
    fn phones_in_five_shapes_an_email_an_otp_and_a_name_after_delivered_to_are_masked() {
        assert_eq!(masked("Call 98765 43210 now"), "Call [phone] now");
        assert_eq!(masked("Ph: 987-654-3210."), "Ph: [phone].");
        assert_eq!(masked("tel 022-12345678"), "tel [phone]");
        assert_eq!(masked("+91 98765 43210"), "[phone]");
        assert_eq!(masked("UK +44 20 7946 0958 office"), "UK [phone] office");
        assert_eq!(
            masked("Pincode 600001 9876543210"),
            "Pincode 600001 [phone]"
        );
        assert_eq!(
            masked("mail ravi.k@example.co.in today"),
            "mail [email] today"
        );
        assert_eq!(
            masked("Share OTP: 482913 with agent"),
            "Share OTP [code] with agent"
        );
        assert_eq!(masked("delivery code - 4821"), "delivery OTP [code]");
        assert_eq!(
            masked("Delivered to Ravi Kumar at 10:30"),
            "Delivered to [name] at 10:30"
        );
        assert_eq!(masked("RECEIVED BY: Anita"), "RECEIVED BY: [name]");
        assert_eq!(
            masked("Consignee name - Priya S."),
            "Consignee name - [name]"
        );
    }

    #[test]
    fn phones_in_other_scripts_digits_and_with_dots_or_brackets_are_masked() {
        assert_eq!(masked("call ९८७६५४३२१० now"), "call [phone] now");
        assert_eq!(masked("call ９８７６５４３２１０"), "call [phone]");
        assert_eq!(masked("Ph 98765.43210"), "Ph [phone]");
        assert_eq!(masked("(+91) 98765 43210"), "([phone]");
        assert_eq!(masked("+91 (98765) 43210 ok"), "[phone] ok");
        assert_eq!(masked("tel 98765  43210"), "tel [phone]");
        assert_eq!(masked("OTP ४८२९१३"), "OTP [code]");
        // Other-script digits that are no phone number stay as written.
        assert_eq!(masked("पिन ६००००१"), "पिन ६००००१");
    }

    #[test]
    fn a_postal_pin_stays_and_a_one_time_pin_is_masked() {
        for text in [
            "Chennai Hub, PIN 600001",
            "PIN: 560034",
            "Arrived at PIN-110001 hub",
        ] {
            assert_eq!(masked(text), text);
        }
        assert_eq!(masked("Delivery PIN 482913"), "Delivery OTP [code]");
        assert_eq!(masked("OTP PIN 600001"), "OTP OTP [code]");
        assert_eq!(masked("PIN 4821"), "OTP [code]");
        assert_eq!(masked("PIN 012345"), "OTP [code]");
    }

    #[test]
    fn delivered_to_self_and_received_by_security_stay() {
        for text in [
            "Delivered to SELF",
            "Received by security",
            "Delivered to the customer",
            "Handed over to branch",
            "Arrived at hub, pin code 600001",
            "AWB 1234567890123 booked 2026-11-25 14:30",
            "Out for delivery",
            "an @ alone",
        ] {
            assert_eq!(masked(text), text);
        }
    }

    #[test]
    fn the_shipments_own_number_is_not_taken_for_a_phone_number() {
        assert_eq!(
            mask_personal("AWB 9876543210 delivered", Some("9876543210")),
            "AWB 9876543210 delivered"
        );
        assert_eq!(masked("AWB 9876543210 delivered"), "AWB [phone] delivered");
    }

    #[test]
    fn text_without_personal_data_is_not_copied() {
        assert!(matches!(
            mask_personal("In transit to Chennai", None),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn a_20_000_character_text_is_masked_in_linear_time() {
        // Hostile shapes repeated: many "@", digits with separators, markers without names.
        for unit in ["a@", "1 ", "delivered to ", "otp ", "+9", "x.y@z", "9-"] {
            let text = unit.repeat(20_000 / unit.len());
            let started = std::time::Instant::now();
            let _ = mask_personal(&text, Some("1234567"));
            assert!(
                started.elapsed() < std::time::Duration::from_millis(500),
                "{unit:?} took {:?}",
                started.elapsed()
            );
        }
    }
}
