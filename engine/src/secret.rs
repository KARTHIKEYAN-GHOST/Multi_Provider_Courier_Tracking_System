//! A value a user gave that must never be shown again: an API key, a password, an account code.
//!
//! It prints as `[secret]` (Debug and Display), cannot be serialized, and a body with the wrong
//! type in its place is refused without repeating what was sent: serde's own message quotes the
//! value (`invalid type: integer 12345678912, expected a string`).

use std::fmt;

use serde::{Deserialize, Deserializer, de::Error as _};

pub struct Secret(String);

impl Secret {
    /// The only way to read the value. Callers hand it to the credential store and nowhere else.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[secret]")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[secret]")
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Any error, whatever serde would have said, becomes the same value-free sentence.
        String::deserialize(deserializer)
            .map(Secret)
            .map_err(|_| D::Error::custom("must be text"))
    }
}

#[cfg(test)]
mod tests {
    use super::Secret;

    #[test]
    fn a_secret_prints_as_a_placeholder_and_never_its_value() {
        let secret: Secret = serde_json::from_str("\"sk-live-abcdef\"").unwrap();
        assert_eq!(format!("{secret:?} {secret}"), "[secret] [secret]");
        assert_eq!(secret.expose(), "sk-live-abcdef");
    }

    #[test]
    fn a_wrong_type_in_a_secrets_place_is_refused_without_its_value() {
        for body in [
            "12345678912",
            "[\"SECRETVALUE\"]",
            "{\"a\":\"SECRETVALUE\"}",
            "true",
        ] {
            let error = serde_json::from_str::<Secret>(body)
                .err()
                .unwrap()
                .to_string();
            assert!(!error.contains("12345678912"), "{error}");
            assert!(!error.contains("SECRETVALUE"), "{error}");
            assert!(error.starts_with("must be text"), "{error}");
        }
    }
}
