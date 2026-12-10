//! Challenges answered with a JSON object (Review_1, part 2): a login, a relogin or a session.
//!
//! The adapter (or the AI build) says which values it asks for: the fields. A person's answer
//! is an object with exactly those keys, each a string. The Engine checks both: what is asked
//! must be small and plain, and an answer that cannot be right is refused before it reaches
//! the courier. Whether the values ARE right is for the courier to say.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The kinds whose answer is a JSON object (the others take one text value).
pub const JSON_KINDS: [&str; 3] = ["login", "relogin", "session"];
/// Every kind a challenge can have.
pub const KINDS: [&str; 5] = ["otp", "captcha", "login", "relogin", "session"];
pub const MAX_FIELDS: usize = 8;
pub const MAX_FIELD_LENGTH: u64 = 4096;
pub const DEFAULT_FIELD_LENGTH: u64 = 256;
/// The whole answer, as JSON.
pub const MAX_ANSWER_BYTES: usize = 16 * 1024;

pub fn takes_fields(kind: &str) -> bool {
    JSON_KINDS.contains(&kind)
}

/// One value a challenge asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnswerField {
    pub name: String,
    pub label: String,
    #[serde(default = "yes")]
    pub secret: bool,
    #[serde(default)]
    pub optional: bool,
    #[serde(default = "default_length")]
    pub max_length: u64,
}

fn yes() -> bool {
    true
}

fn default_length() -> u64 {
    DEFAULT_FIELD_LENGTH
}

fn plain_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z'))
        && name.len() <= 32
        && bytes.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
}

/// The fields as asked for, checked: 1 to 8 of them, plain unique names, short labels without
/// control characters, lengths 1 to 4096. The result has every default filled in.
pub fn check_fields(value: &Value) -> Result<Vec<AnswerField>, &'static str> {
    let Some(items) = value.as_array() else {
        return Err("fields must be a list");
    };
    if items.is_empty() || items.len() > MAX_FIELDS {
        return Err("fields must list 1 to 8 values");
    }
    let mut fields: Vec<AnswerField> = Vec::with_capacity(items.len());
    for item in items {
        let field: AnswerField = serde_json::from_value(item.clone())
            .map_err(|_| "a field must have a name and a label, and nothing unknown")?;
        if !plain_name(&field.name) {
            return Err("a field's name must be lower-case letters, digits and underscores");
        }
        let label_length = field.label.chars().count();
        // No control or text-direction characters: a label is shown to a person, and the AI
        // build writes them after reading a stranger's page.
        if !(1..=80).contains(&label_length) || field.label.chars().any(crate::text::unsafe_to_show)
        {
            return Err(
                "a field's label must be 1 to 80 characters, without control or direction characters",
            );
        }
        if !(1..=MAX_FIELD_LENGTH).contains(&field.max_length) {
            return Err("a field's max_length must be 1 to 4096");
        }
        if fields.iter().any(|f| f.name == field.name) {
            return Err("two fields have the same name");
        }
        fields.push(field);
    }
    Ok(fields)
}

/// Checks a person's answer against the fields: only their keys, every value a string, the
/// required ones present and not empty, none too long or with control characters, the whole
/// answer at most 16 KiB.
pub fn check_answer(
    answer: &Map<String, Value>,
    fields: &[AnswerField],
) -> Result<(), &'static str> {
    if serde_json::to_vec(answer).map_or(true, |bytes| bytes.len() > MAX_ANSWER_BYTES) {
        return Err("the answer is too large");
    }
    // At least one value: an answer of nothing is no answer. Except where every value is
    // optional (a question for the customer's own details, 2026-12-10): leaving all of them
    // out says "skip", and the adapter keeps the result it has.
    if !fields.iter().all(|f| f.optional)
        && !answer
            .values()
            .any(|v| v.as_str().is_some_and(|text| !text.is_empty()))
    {
        return Err("the answer has no value");
    }
    for key in answer.keys() {
        if !fields.iter().any(|f| &f.name == key) {
            return Err("the answer has a value that was not asked for");
        }
    }
    for field in fields {
        match answer.get(&field.name) {
            None if field.optional => {}
            None => return Err("the answer leaves out a value that is needed"),
            Some(Value::String(text)) => {
                let length = text.chars().count() as u64;
                if length == 0 && !field.optional {
                    return Err("the answer leaves out a value that is needed");
                }
                if length > field.max_length {
                    return Err("a value of the answer is too long");
                }
                if text.chars().any(char::is_control) {
                    return Err("a value of the answer contains control characters");
                }
            }
            Some(_) => return Err("every value of the answer must be text"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn login() -> Vec<AnswerField> {
        check_fields(&json!([
            {"name": "username", "label": "User name", "secret": false},
            {"name": "password", "label": "Password"},
            {"name": "otp", "label": "Code", "optional": true, "max_length": 8},
        ]))
        .unwrap()
    }

    fn answer(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn defaults_are_filled_in() {
        let fields = login();
        assert!(fields[1].secret && !fields[1].optional);
        assert_eq!(fields[1].max_length, DEFAULT_FIELD_LENGTH);
        assert!(!fields[0].secret);
    }

    #[test]
    fn fields_that_cannot_be_asked_are_refused() {
        for bad in [
            json!([]),
            json!({"name": "a", "label": "A"}),
            json!([{"name": "A", "label": "A"}]),
            json!([{"name": "a", "label": ""}]),
            json!([{"name": "a", "label": "a\nb"}]),
            json!([{"name": "a", "label": "Pass\u{202E}drow"}]),
            json!([{"name": "a", "label": "A", "max_length": 0}]),
            json!([{"name": "a", "label": "A", "max_length": 4097}]),
            json!([{"name": "a", "label": "A", "colour": "red"}]),
            json!([{"name": "a", "label": "A"}, {"name": "a", "label": "B"}]),
            json!([{"name": "a".repeat(33), "label": "A"}]),
            Value::Array(
                (0..9)
                    .map(|n| json!({"name": format!("f{n}"), "label": "F"}))
                    .collect(),
            ),
        ] {
            assert!(check_fields(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_answer_of_nothing_is_a_skip_only_where_every_value_is_optional() {
        let optional = check_fields(&json!([
            {"name": "mobile", "label": "Mobile number", "secret": false, "optional": true},
        ]))
        .unwrap();
        check_answer(&answer(json!({})), &optional).unwrap();
        check_answer(&answer(json!({"mobile": ""})), &optional).unwrap();
        let needed = check_fields(&json!([
            {"name": "username", "label": "User", "secret": false},
            {"name": "otp", "label": "Code", "optional": true},
        ]))
        .unwrap();
        assert!(check_answer(&answer(json!({})), &needed).is_err());
        assert!(check_answer(&answer(json!({"otp": ""})), &needed).is_err());
    }

    #[test]
    fn a_fitting_answer_is_accepted_and_the_optional_value_may_be_left_out() {
        let fields = login();
        check_answer(&answer(json!({"username": "u", "password": "p"})), &fields).unwrap();
        check_answer(
            &answer(json!({"username": "u", "password": "p", "otp": "123456"})),
            &fields,
        )
        .unwrap();
        check_answer(
            &answer(json!({"username": "u", "password": "p", "otp": ""})),
            &fields,
        )
        .unwrap();
    }

    #[test]
    fn answers_that_cannot_be_right_are_refused() {
        let fields = login();
        for bad in [
            json!({"username": "u"}),
            json!({"username": "", "password": "p"}),
            json!({"username": "u", "password": "p", "extra": "x"}),
            json!({"username": "u", "password": 5}),
            json!({"username": "u", "password": "p", "otp": "123456789"}),
            json!({"username": "u", "password": "p\n"}),
            json!({"username": "u", "password": "x".repeat(257)}),
        ] {
            assert!(
                check_answer(&answer(bad.clone()), &fields).is_err(),
                "{bad}"
            );
        }
        let big = check_fields(&json!([
            {"name": "a", "label": "A", "max_length": 4096},
            {"name": "b", "label": "B", "max_length": 4096},
            {"name": "c", "label": "C", "max_length": 4096},
            {"name": "d", "label": "D", "max_length": 4096},
            {"name": "e", "label": "E", "max_length": 4096},
        ]))
        .unwrap();
        let x = "x".repeat(4000);
        let too_large = json!({"a": x, "b": x, "c": x, "d": x, "e": x});
        assert_eq!(
            check_answer(&answer(too_large), &big),
            Err("the answer is too large")
        );
    }
}
