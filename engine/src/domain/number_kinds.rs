//! Number formats with a strong shape and a check digit (Phase 9, A13). A typo in such a number
//! is caught before the courier says "not found", and a number of another format at a courier
//! is named for what it looks like. Only these four are recognised: bare digit formats (FedEx,
//! DHL) share their shape with too many transporters' receipts to say anything (P11).
//!
//! A wrong check digit is a warning, never a refusal: the courier is the authority.

/// A recognised number format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// UPU S10, used by postal services: `RR473124829GB`.
    UpuS10,
    /// UPS: `1Z` and 16 letters and digits.
    Ups,
    /// ISO 6346 sea container: `CSQU3054383`.
    Container,
    /// IATA air waybill, written `020-12345675`.
    IataAwb,
}

/// The format of a stored number (upper case, as `tracking_number::parse` keeps it), by its
/// exact shape only.
pub fn recognise(number: &str) -> Option<Kind> {
    let b = number.as_bytes();
    let letters = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_uppercase);
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    match b.len() {
        13 if letters(0..2) && digits(2..11) && letters(11..13) => Some(Kind::UpuS10),
        18 if number.starts_with("1Z")
            && b[2..]
                .iter()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) =>
        {
            Some(Kind::Ups)
        }
        11 if letters(0..4) && matches!(b[3], b'U' | b'J' | b'Z') && digits(4..11) => {
            Some(Kind::Container)
        }
        12 if digits(0..3) && b[3] == b'-' && digits(4..12) => Some(Kind::IataAwb),
        _ => None,
    }
}

/// Whether the number's check digit is right for its format. The caller passes a number
/// `recognise` gave the kind of.
pub fn check_digit_ok(kind: Kind, number: &str) -> bool {
    let b = number.as_bytes();
    let digit = |c: u8| u32::from(c - b'0');
    match kind {
        Kind::UpuS10 => {
            let weights = [8, 6, 4, 2, 3, 5, 9, 7];
            let sum: u32 = b[2..10]
                .iter()
                .zip(weights)
                .map(|(&c, w)| digit(c) * w)
                .sum();
            let check = match 11 - sum % 11 {
                10 => 0,
                11 => 5,
                n => n,
            };
            check == digit(b[10])
        }
        Kind::Ups => {
            let value = |c: u8| {
                if c.is_ascii_digit() {
                    digit(c)
                } else {
                    (u32::from(c - b'A') + 2) % 10
                }
            };
            let sum: u32 = b[2..17]
                .iter()
                .enumerate()
                .map(|(i, &c)| if i % 2 == 0 { value(c) } else { 2 * value(c) })
                .sum();
            (10 - sum % 10) % 10 == digit(b[17])
        }
        Kind::Container => {
            let letter = |c: u8| {
                // A is 10, and every value that is a multiple of 11 is skipped.
                let mut value = 10;
                for _ in b'A'..c {
                    value += 1;
                    if value % 11 == 0 {
                        value += 1;
                    }
                }
                value
            };
            let sum: u32 = b[..10]
                .iter()
                .enumerate()
                .map(|(i, &c)| {
                    let v = if c.is_ascii_digit() {
                        digit(c)
                    } else {
                        letter(c)
                    };
                    v << i
                })
                .sum();
            sum % 11 % 10 == digit(b[10])
        }
        Kind::IataAwb => {
            let serial: u32 = number[4..11].parse().unwrap_or(0);
            serial % 7 == digit(b[11])
        }
    }
}

/// The format named for a sentence, without an article: "this UPS number".
pub fn family_noun(kind: Kind) -> &'static str {
    match kind {
        Kind::UpuS10 => "postal (UPU) number",
        Kind::Ups => "UPS number",
        Kind::Container => "sea container number",
        Kind::IataAwb => "air cargo waybill",
    }
}

/// The format with its article: "a UPS number".
pub fn family_name(kind: Kind) -> &'static str {
    match kind {
        Kind::UpuS10 => "a postal (UPU) number",
        Kind::Ups => "a UPS number",
        Kind::Container => "a sea container number",
        Kind::IataAwb => "an air cargo waybill",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(number: &str) -> bool {
        check_digit_ok(recognise(number).expect(number), number)
    }

    #[test]
    fn the_public_examples_of_each_standard_pass_and_a_changed_digit_fails() {
        for (good, bad) in [
            ("RR473124829GB", "RR473124828GB"),
            ("1Z999AA10123456784", "1Z999AA10123456785"),
            ("CSQU3054383", "CSQU3054384"),
            ("020-12345675", "020-12345674"),
        ] {
            assert!(ok(good), "{good}");
            assert!(!ok(bad), "{bad}");
        }
    }

    #[test]
    fn each_format_is_recognised_by_its_exact_shape_only() {
        assert_eq!(recognise("RR473124829GB"), Some(Kind::UpuS10));
        assert_eq!(recognise("1Z999AA10123456784"), Some(Kind::Ups));
        assert_eq!(recognise("CSQU3054383"), Some(Kind::Container));
        assert_eq!(recognise("020-12345675"), Some(Kind::IataAwb));
        for other in [
            "1234567890",
            "RR473124829G",
            "CSQA3054383",
            "02012345675",
            "1Z99",
            "",
        ] {
            assert_eq!(recognise(other), None, "{other}");
        }
    }

    #[test]
    fn s10_check_digits_ten_and_eleven_become_zero_and_five() {
        // Sums leaving 1 (check 10 -> 0) and 0 (check 11 -> 5).
        let with = |serial: &str| {
            (0..10)
                .map(|d| format!("AA{serial}{d}IN"))
                .find(|n| ok(n))
                .unwrap()
        };
        assert!(with("00000000").ends_with("5IN"), "sum 0: check 5");
        assert!(with("10000000").ends_with("3IN"), "sum 8: check 3");
    }
}
