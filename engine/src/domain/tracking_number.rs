//! Tracking-number validation and normalization.
//!
//! Couriers print numbers with spaces, brackets, slashes and in other scripts ("IND-67101
//! (LR)", "AB 12/34#56", Devanagari digits), so any printable text is accepted. What is
//! refused is what cannot be a printed number and can hide or reorder text: control,
//! invisible and text-direction characters, line breaks, private-use characters and
//! noncharacters. Unassigned code points are NOT refused: Rust's and Python's Unicode tables
//! differ in age, and a worker must never refuse a number the Engine accepted.
//!
//! The same shipment must map to the same row whether the user typed `ab-123` or ` AB 123 `:
//! ASCII letters are upper-cased in the stored number (every live adapter relies on it), and
//! `match_key` compares numbers with spaces, dashes and case ignored.

use unicode_normalization::UnicodeNormalization;
use unicode_properties::{GeneralCategory as G, GeneralCategoryGroup, UnicodeGeneralCategory};

/// The longest number, in characters (not bytes: 100 Devanagari digits are 300 bytes).
pub const MAX_LEN: usize = 100;
/// Input longer than this is refused before any other work, so a huge paste costs nothing.
pub const MAX_INPUT_CHARS: usize = 400;

const TOO_LONG: &str = "must be at most 100 characters";

/// The kind of number a label in the input named ("LR IND-67101", "123 (AWB)").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NumberType {
    Lr,
    Awb,
    Docket,
    Consignment,
    Cnote,
    Waybill,
    Gr,
    Bilty,
    /// A phone number given as the number (Phase 9, A16): a person's, kept private.
    Phone,
    /// An e-mail address given as the number (A16).
    Email,
}

impl NumberType {
    /// The value stored in `shipments.number_type` and `tracking_requests.number_type`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lr => "LR",
            Self::Awb => "AWB",
            Self::Docket => "DOCKET",
            Self::Consignment => "CONSIGNMENT",
            Self::Cnote => "CNOTE",
            Self::Waybill => "WAYBILL",
            Self::Gr => "GR",
            Self::Bilty => "BILTY",
            Self::Phone => "PHONE",
            Self::Email => "EMAIL",
        }
    }
}

/// Every spelling of a label, longest first so "C NOTE" wins over a shorter word.
/// GR and BILTY are the words Indian transporters use for the same lorry receipt as LR.
const LABELS: &[(&str, NumberType)] = &[
    ("CONSIGNMENT", NumberType::Consignment),
    ("WAY BILL", NumberType::Waybill),
    ("WAYBILL", NumberType::Waybill),
    ("C-NOTE", NumberType::Cnote),
    ("C NOTE", NumberType::Cnote),
    ("DOCKET", NumberType::Docket),
    ("CNOTE", NumberType::Cnote),
    ("BILTY", NumberType::Bilty),
    ("AWB", NumberType::Awb),
    // A lorry receipt number as some couriers' sites call it ("LRN"; 2026-12-10, Delhivery).
    ("LRN", NumberType::Lr),
    ("LR", NumberType::Lr),
    ("GR", NumberType::Gr),
];

/// A number as it is stored and sent, its comparison key and the label the user gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parsed {
    pub number: String,
    pub key: String,
    pub number_type: Option<NumberType>,
}

/// A character that may not appear in a number: control (Cc), format/invisible (Cf, which
/// holds the text-direction marks), line and paragraph separators, private use, surrogates,
/// and the noncharacters. These categories are stable across Unicode versions.
pub fn forbidden(c: char) -> bool {
    let code = c as u32;
    matches!(
        c.general_category(),
        G::Control
            | G::Format
            | G::LineSeparator
            | G::ParagraphSeparator
            | G::PrivateUse
            | G::Surrogate
    ) || (0xFDD0..=0xFDEF).contains(&code)
        || code & 0xFFFE == 0xFFFE
        // The whole invisible-operator block, its unassigned U+2065 too: the database refuses
        // the block (0057), so a number holding it must be refused here, not by an INSERT
        // that fails (review of Phase 7.3).
        || (0x2060..=0x206F).contains(&code)
}

/// Checks and normalizes what a user typed. Each error is a fixed sentence that never holds
/// the value, so it can be shown and logged.
pub fn parse(input: &str) -> Result<Parsed, &'static str> {
    if input.chars().count() > MAX_INPUT_CHARS {
        return Err(TOO_LONG);
    }
    // A newline or tab at either end comes from a paste and is forgiven; inside it is refused.
    let trimmed = input.trim();
    if trimmed.chars().any(forbidden) {
        return Err(
            "may not contain control, invisible or text-direction characters or line breaks",
        );
    }
    let composed: String = trimmed.nfc().collect();
    let spaced = collapse_spaces(&composed);
    let (number, number_type) = match strip_label(&spaced) {
        Some((rest, kind)) => (rest.to_string(), Some(kind)),
        None => (spaced, None),
    };
    if number.is_empty() {
        return Err("must not be empty");
    }
    if number.chars().count() > MAX_LEN {
        return Err(TOO_LONG);
    }
    if !number.chars().any(|c| {
        matches!(
            c.general_category_group(),
            GeneralCategoryGroup::Letter | GeneralCategoryGroup::Number
        )
    }) {
        return Err("must contain a letter or a digit");
    }
    // A label the user gave wins: "LR 9876543210" is a lorry receipt, not a phone number.
    let number_type = number_type.or_else(|| personal_kind(&number));
    let number = number.to_ascii_uppercase();
    let key = match_key(&number);
    Ok(Parsed {
        number,
        key,
        number_type,
    })
}

/// Whether the number is a phone number or an e-mail address (A16): a person's details, which
/// some couriers track by. A phone number holds only digits, spaces, "+", "-" and brackets: 10
/// digits starting with 6 to 9 (an Indian mobile number), or "+" or "00" and 8 to 15 digits.
pub fn personal_kind(number: &str) -> Option<NumberType> {
    if let Some((local, domain)) = number.split_once('@') {
        let email = !local.is_empty()
            && !domain.contains('@')
            && domain.contains('.')
            && !domain.starts_with('.')
            && !domain.ends_with('.')
            && number.chars().count() <= MAX_LEN
            && !number.contains(' ');
        return email.then_some(NumberType::Email);
    }
    if !number
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, ' ' | '+' | '-' | '(' | ')'))
    {
        return None;
    }
    let digits: String = number.chars().filter(char::is_ascii_digit).collect();
    let international = number.starts_with('+') || number.starts_with("00");
    let phone = if international {
        (8..=15).contains(&digits.trim_start_matches("00").len())
    } else {
        digits.len() == 10 && digits.starts_with(['6', '7', '8', '9'])
    };
    phone.then_some(NumberType::Phone)
}

/// The stored form of the input, or why it is not acceptable.
pub fn normalize(input: &str) -> Result<String, &'static str> {
    parse(input).map(|p| p.number)
}

/// The key two spellings of one number share ("ab-12 34", "AB/1234", fullwidth "ＡＢ１２３４",
/// a Cyrillic "АВ1234" or Devanagari digits): NFKC, letters that look Latin folded to Latin,
/// digits of every script to ASCII, lower case, and only letters and digits kept (Phase 9, A12).
/// A number of symbols only keeps the looser key. Only for comparing and de-duplicating; never
/// sent anywhere.
pub fn match_key(number: &str) -> String {
    let key: String = number
        .nfkc()
        .map(fold)
        .flat_map(char::to_lowercase)
        .filter(|c| {
            matches!(
                c.general_category_group(),
                GeneralCategoryGroup::Letter | GeneralCategoryGroup::Number
            )
        })
        .collect();
    if key.is_empty() {
        loose_key(number)
    } else {
        key
    }
}

/// The key before Phase 9 (version 1: spaces, dashes and case ignored), still held by rows
/// stored before until maintenance rewrites them; a lookup also finds those by it.
pub fn legacy_key(number: &str) -> String {
    number
        .nfkc()
        .flat_map(char::to_lowercase)
        .filter(|c| !c.is_whitespace() && c.general_category() != G::DashPunctuation)
        .collect()
}

/// `legacy_key` with look-alike letters and other scripts' digits folded: symbols are kept, so
/// a shape still tells "AB/12" from "AB12".
fn loose_key(number: &str) -> String {
    number
        .nfkc()
        .map(fold)
        .flat_map(char::to_lowercase)
        .filter(|c| {
            !c.is_whitespace() && c.general_category() != G::DashPunctuation && !forbidden(*c)
        })
        .collect()
}

/// The zero of each block of decimal digits a courier's number may be typed in.
const DIGIT_ZEROS: [u32; 12] = [
    0x0966, 0x09E6, 0x0A66, 0x0AE6, 0x0B66, 0x0BE6, 0x0C66, 0x0CE6, 0x0D66, 0x0660, 0x06F0, 0x0E50,
];

/// A Cyrillic or Greek letter that looks like a Latin one becomes that Latin letter, and a
/// digit of another script its ASCII digit: "ЕЕ123" typed on a Russian keyboard is "EE123".
pub fn fold(c: char) -> char {
    let code = c as u32;
    if let Some(zero) = DIGIT_ZEROS.iter().find(|&&z| (z..z + 10).contains(&code)) {
        return char::from(b'0' + (code - zero) as u8);
    }
    match c {
        'А' | 'Α' => 'A',
        'В' | 'Β' => 'B',
        'Е' | 'Ε' => 'E',
        'Ζ' => 'Z',
        'Н' | 'Η' => 'H',
        'Ι' => 'I',
        'К' | 'Κ' => 'K',
        'М' | 'Μ' => 'M',
        'Ν' => 'N',
        'О' | 'Ο' => 'O',
        'Р' | 'Ρ' => 'P',
        'С' => 'C',
        'Т' | 'Τ' => 'T',
        'Х' | 'Χ' => 'X',
        'У' | 'Υ' => 'Y',
        'а' => 'a',
        'е' => 'e',
        'о' | 'ο' => 'o',
        'р' => 'p',
        'с' => 'c',
        'у' => 'y',
        'х' => 'x',
        other => other,
    }
}

/// Whether `text` is a number exactly as `parse` stores it: 1 to 100 characters, nothing
/// forbidden, no space but U+0020 and never two in a row or at either end, no ASCII a-z.
/// The adapter SDK's `TrackingNumber` mirrors this rule in Python.
pub fn is_stored_form(text: &str) -> bool {
    let length = text.chars().count();
    (1..=MAX_LEN).contains(&length)
        && !text.starts_with(' ')
        && !text.ends_with(' ')
        && !text.contains("  ")
        && !text.chars().any(|c| {
            forbidden(c)
                || c.is_ascii_lowercase()
                || (c != ' ' && c.general_category() == G::SpaceSeparator)
        })
}

/// The pattern of a number: each letter becomes 'A', each decimal digit '9', anything else
/// stays itself; case, spaces and dashes are ignored. Comparing shapes tells whether a number
/// looks like a courier's example without a regular expression (linear time, no ReDoS).
pub fn shape(text: &str) -> String {
    loose_key(text)
        .chars()
        .map(|c| match c.general_category_group() {
            GeneralCategoryGroup::Letter => 'A',
            _ if c.general_category() == G::DecimalNumber => '9',
            _ => c,
        })
        .collect()
}

/// Every run of space separators (U+00A0, U+3000, ...) becomes one plain space.
fn collapse_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for c in text.chars() {
        if c.general_category() == G::SpaceSeparator {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    out
}

/// Takes off a number-type label: a suffix "(LR)" / "[AWB]", or a prefix "LR ", "LR:",
/// "LR#", "LR No.", "AWB Number". "LR-123" and "LR123" are left alone: they may be the
/// number itself. Returns `None` when there is no label or nothing would be left.
fn strip_label(text: &str) -> Option<(&str, NumberType)> {
    strip_suffix_label(text).or_else(|| strip_prefix_label(text))
}

fn label_at_start(text: &str) -> Option<(&str, NumberType)> {
    LABELS.iter().find_map(|&(label, kind)| {
        let head = text.get(..label.len())?;
        head.eq_ignore_ascii_case(label)
            .then(|| (&text[label.len()..], kind))
    })
}

fn strip_suffix_label(text: &str) -> Option<(&str, NumberType)> {
    let body = text.strip_suffix([')', ']'])?;
    let open = body.rfind(['(', '['])?;
    let inner = body[open + 1..].trim_matches(' ');
    let (after, kind) = label_at_start(inner)?;
    if !after.is_empty() {
        return None;
    }
    let rest = body[..open].trim_end_matches(' ');
    (!rest.is_empty()).then_some((rest, kind))
}

fn strip_prefix_label(text: &str) -> Option<(&str, NumberType)> {
    let (after, kind) = label_at_start(text)?;
    let spaced = after.trim_start_matches(' ');
    let had_space = spaced.len() != after.len();
    let rest = if let Some(r) = spaced.strip_prefix([':', '#']) {
        r
    } else if let Some(r) = word_prefix(spaced, "NUMBER").or_else(|| word_prefix(spaced, "NO"))
        && had_space
    {
        // "LR No. 5", "AWB Number: 5"; a "#" or ":" may follow the word too.
        let r = r.strip_prefix('.').unwrap_or(r).trim_start_matches(' ');
        r.strip_prefix([':', '#']).unwrap_or(r)
    } else if had_space {
        spaced
    } else {
        return None;
    };
    let rest = rest.trim_start_matches(' ');
    (!rest.is_empty()).then_some((rest, kind))
}

/// `text` without a leading `word` (any case) that is not followed by a letter, so "LR
/// NOTE5" keeps its "NOTE5".
fn word_prefix<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let head = text.get(..word.len())?;
    let rest = &text[word.len()..];
    (head.eq_ignore_ascii_case(word)
        && !rest
            .chars()
            .next()
            .is_some_and(|c| c.general_category_group() == GeneralCategoryGroup::Letter))
    .then_some(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_and_uppercases() {
        assert_eq!(normalize("  dummy-ok-1 ").unwrap(), "DUMMY-OK-1");
        assert_eq!(normalize("1Z999/aa.10_x").unwrap(), "1Z999/AA.10_X");
    }

    #[test]
    fn rejects_empty_and_blank() {
        assert!(normalize("").is_err());
        assert!(normalize("   ").is_err());
    }

    #[test]
    fn a_number_with_spaces_brackets_and_symbols_is_kept_with_one_inner_space() {
        assert_eq!(
            normalize("ab  12/34#56 (x) + \\ : , & ' @").unwrap(),
            "AB 12/34#56 (X) + \\ : , & ' @"
        );
        // A no-break space and an ideographic space become one plain space.
        assert_eq!(normalize("AB\u{a0}\u{3000}12").unwrap(), "AB 12");
    }

    #[test]
    fn a_trailing_newline_or_tab_from_a_paste_is_trimmed() {
        assert_eq!(normalize("\tAB12\r\n").unwrap(), "AB12");
    }

    #[test]
    fn refuses_only_control_invisible_and_direction_characters() {
        for bad in [
            "AB\n1",
            "AB\t1",
            "AB\u{0}1",
            "AB\u{1b}1",
            "AB\u{202e}1",
            "AB\u{2066}1",
            "AB\u{200b}1",
            "AB\u{200d}1",
            "AB\u{feff}1",
            "AB\u{ad}1",
            "AB\u{e000}1",
            "AB\u{2028}1",
            "AB\u{85}1",
            "AB\u{fdd0}1",
            "AB\u{fffe}1",
        ] {
            assert!(normalize(bad).is_err(), "{bad:?} should be refused");
        }
        for good in ["AB C", "ÄB1", "AB'1", "AB%1", "-ABC", "AB;DROP"] {
            assert!(normalize(good).is_ok(), "{good:?} should be accepted");
        }
    }

    #[test]
    fn errors_never_hold_the_value() {
        let err = normalize("SECRET\u{202e}VALUE").unwrap_err();
        assert!(!err.contains("SECRET"));
    }

    #[test]
    fn length_is_counted_in_characters_up_to_one_hundred() {
        assert!(normalize(&"A".repeat(100)).is_ok());
        assert!(normalize(&"A".repeat(101)).is_err());
        assert!(normalize(&"१".repeat(100)).is_ok());
        assert!(normalize(&"१".repeat(101)).is_err());
        assert!(normalize(&"ä".repeat(101)).is_err());
        // Over 400 characters is refused before any work, even if trimming would shorten it.
        let padded = format!("{}A{}", " ".repeat(200), " ".repeat(200));
        assert_eq!(normalize(&padded), Err(TOO_LONG));
    }

    #[test]
    fn devanagari_and_arabic_indic_digits_with_marks_are_accepted_unchanged() {
        assert_eq!(normalize("क्र १२३४").unwrap(), "क्र १२३४");
        assert_eq!(normalize("٤٥٦٧").unwrap(), "٤٥٦٧");
    }

    #[test]
    fn ascii_is_upper_cased_and_other_letters_are_not() {
        assert_eq!(normalize("abä").unwrap(), "ABä");
        assert_eq!(normalize("straße").unwrap(), "STRAßE");
    }

    #[test]
    fn a_label_before_or_after_the_number_is_taken_off_and_remembered() {
        for (input, number, kind) in [
            ("IND-67101 (LR)", "IND-67101", NumberType::Lr),
            ("IND-67101 [lr]", "IND-67101", NumberType::Lr),
            ("LR IND-67101", "IND-67101", NumberType::Lr),
            ("LR: IND-67101", "IND-67101", NumberType::Lr),
            ("lr no. IND-67101", "IND-67101", NumberType::Lr),
            ("319823622 (LRN)", "319823622", NumberType::Lr),
            ("LRN: 319823622", "319823622", NumberType::Lr),
            ("lrn 319823622", "319823622", NumberType::Lr),
            ("Docket # 123", "123", NumberType::Docket),
            ("AWB 1234", "1234", NumberType::Awb),
            ("AWB Number: 1234", "1234", NumberType::Awb),
            ("C-Note 55", "55", NumberType::Cnote),
            ("way bill 9", "9", NumberType::Waybill),
            ("GR 4471", "4471", NumberType::Gr),
            ("Bilty#77", "77", NumberType::Bilty),
        ] {
            let parsed = parse(input).unwrap();
            assert_eq!(parsed.number, number, "{input:?}");
            assert_eq!(parsed.number_type, Some(kind), "{input:?}");
        }
    }

    #[test]
    fn a_label_joined_to_the_number_is_kept_as_part_of_it() {
        for input in ["LR-123", "LR123", "LRN123", "AWBX 1", "LR NOTE5"] {
            let parsed = parse(input).unwrap();
            if input == "LR NOTE5" {
                // A space after the label still strips it, but "NOTE5" is not "No.".
                assert_eq!(parsed.number, "NOTE5");
                continue;
            }
            assert_eq!(parsed.number, input, "{input:?}");
            assert_eq!(parsed.number_type, None, "{input:?}");
        }
    }

    #[test]
    fn a_label_alone_is_kept_as_the_number() {
        let parsed = parse("(LR)").unwrap();
        assert_eq!(parsed.number, "(LR)");
        assert_eq!(parsed.number_type, None);
        assert_eq!(parse("LR").unwrap().number, "LR");
        assert_eq!(parse("LR:").unwrap().number, "LR:");
    }

    #[test]
    fn symbols_without_a_letter_or_digit_are_refused() {
        assert!(normalize("!!!").is_err());
        assert!(normalize("- / #").is_err());
    }

    #[test]
    fn spellings_of_one_number_share_a_match_key() {
        assert_eq!(match_key("ab-12 34"), match_key("AB1234"));
        assert_eq!(match_key("ＡＢ１２３４"), match_key("AB1234"));
        assert_eq!(parse("ab-12 34").unwrap().key, "ab1234");
    }

    #[test]
    fn the_shape_maps_letters_and_digits_and_ignores_dashes() {
        assert_eq!(shape("D1234-5678"), "A99999999");
        assert_eq!(shape("ab 12/3"), "AA99/9");
    }

    #[test]
    fn every_parsed_number_is_in_stored_form() {
        for input in ["ab  12", "\tx\u{a0}y\n", "IND-67101 (LR)", "क्र १२३४", "a'b"] {
            let number = normalize(input).unwrap();
            assert!(is_stored_form(&number), "{number:?}");
        }
        for bad in ["", " A", "A ", "A  B", "ab", "A\u{a0}B", "A\u{202e}B"] {
            assert!(!is_stored_form(bad), "{bad:?}");
        }
        assert!(!is_stored_form(&"A".repeat(101)));
    }

    #[test]
    fn a_cyrillic_e_fullwidth_digits_and_devanagari_digits_give_the_latin_key() {
        assert_eq!(match_key("\u{415}E123"), "ee123");
        assert_eq!(match_key("EE\u{FF11}\u{FF12}\u{FF13}"), "ee123");
        assert_eq!(match_key("EE\u{967}\u{968}\u{969}"), "ee123");
        assert_eq!(match_key("\u{391}\u{392}\u{E51}"), "ab1");
    }

    #[test]
    fn spaced_and_slashed_spellings_share_a_key() {
        assert_eq!(match_key("EE 123 456 789 IN"), match_key("EE123456789IN"));
        assert_eq!(match_key("AB/12"), match_key("AB12"));
        assert_eq!(match_key("AB#12"), match_key("ab.12"));
    }

    #[test]
    fn a_number_of_symbols_only_keeps_a_key_and_the_old_key_is_unchanged() {
        assert_eq!(match_key("#/#"), "#/#");
        assert_eq!(legacy_key("ab-12 34"), "ab1234");
        assert_eq!(legacy_key("AB/12"), "ab/12");
    }

    #[test]
    fn a_phone_number_or_an_email_given_as_the_number_is_named_so() {
        let kind = |text: &str| parse(text).unwrap().number_type;
        assert_eq!(kind("98765 43210"), Some(NumberType::Phone));
        assert_eq!(kind("+44 20 7946 0958"), Some(NumberType::Phone));
        assert_eq!(kind("ravi@example.com"), Some(NumberType::Email));
        assert_eq!(
            parse("ravi@example.com").unwrap().number,
            "RAVI@EXAMPLE.COM"
        );
        assert_eq!(kind("LR 9876543210"), Some(NumberType::Lr));
        assert_eq!(kind("1234567890"), None);
        assert_eq!(kind("AB@CD"), None);
        assert_eq!(kind("123456789012"), None);
    }
}
