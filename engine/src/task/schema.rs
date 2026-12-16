//! The JSON Schema subset a general task describes its inputs and its result with.
//!
//! Small on purpose: every keyword below is enforced, and a schema with any other keyword is
//! refused when the task is loaded ([`check`]), so a rule somebody wrote is never ignored in
//! silence. Problems name the place and the rule, never the value: inputs and results are
//! the user's.

use std::fmt;

use serde_json::{Map, Value};

/// Keywords that say nothing about validity.
const NOTES: &[&str] = &["$schema", "title", "description", "examples"];
const TYPES: &[&str] = &[
    "object", "array", "string", "integer", "number", "boolean", "null",
];
const FORMATS: &[&str] = &["date", "date-time", "uri"];
/// An input that is an uploaded file (DAF Phase 15): the value is the file's id. Only an input
/// of its own may be one (`general::inputs_schema` sees to it), so `check` refuses it elsewhere.
pub const FILE: &str = "file";
/// How deep a schema, or a value checked against one, may nest.
const MAX_DEPTH: usize = 20;
/// Problems reported at most: the first ones say enough.
const MAX_PROBLEMS: usize = 10;

/// One problem: where (`items[2].price`, empty for the whole value) and what.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub at: String,
    pub problem: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.at.is_empty() {
            f.write_str(&self.problem)
        } else {
            write!(f, "{}: {}", self.at, self.problem)
        }
    }
}

/// The problems as one sentence.
pub fn sentence(problems: &[Problem]) -> String {
    problems
        .iter()
        .map(Problem::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

fn join(at: &str, name: &str) -> String {
    if at.is_empty() {
        name.to_string()
    } else {
        format!("{at}.{name}")
    }
}

// --------------------------------------------------------------------- the schema itself

/// Whether `schema` uses only what [`validate`] enforces; else the first reason it does not.
pub fn check(schema: &Value) -> Result<(), String> {
    check_at(schema, "", 0)
}

fn check_at(schema: &Value, at: &str, depth: usize) -> Result<(), String> {
    let here = if at.is_empty() { "the schema" } else { at };
    if depth > MAX_DEPTH {
        return Err(format!("{here} nests too deep"));
    }
    let Some(schema) = schema.as_object() else {
        return Err(format!("{here} must be an object"));
    };
    for (keyword, rule) in schema {
        let wrong = |what: &str| Err(format!("{here}: {keyword} must be {what}"));
        match keyword.as_str() {
            word if NOTES.contains(&word) => {}
            "type" => {
                let names = types_of(rule);
                if names.is_empty() || !names.iter().all(|n| TYPES.contains(n)) {
                    return wrong("one of the JSON types, or a list of them");
                }
            }
            "required" => {
                let Some(names) = rule.as_array() else {
                    return wrong("a list of names");
                };
                for name in names {
                    let Some(name) = name.as_str() else {
                        return wrong("a list of names");
                    };
                    // A required name nobody described could never be explained to the user.
                    if schema.get("properties").and_then(|p| p.get(name)).is_none() {
                        return Err(format!(
                            "{here}: {name} is required but not in its properties"
                        ));
                    }
                }
            }
            "properties" => {
                let Some(properties) = rule.as_object() else {
                    return wrong("an object");
                };
                for (name, inner) in properties {
                    check_at(inner, &join(at, name), depth + 1)?;
                }
            }
            "additionalProperties" => {
                if !rule.is_boolean() {
                    check_at(rule, &join(at, "*"), depth + 1)?;
                }
            }
            "items" => check_at(rule, &format!("{at}[]"), depth + 1)?,
            "enum" => {
                if rule.as_array().is_none_or(Vec::is_empty) {
                    return wrong("a list with at least one value");
                }
            }
            "const" => {}
            "minLength" | "maxLength" | "minItems" | "maxItems" => {
                if rule.as_u64().is_none() {
                    return wrong("a whole number, 0 or more");
                }
            }
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => {
                if !rule.is_number() {
                    return wrong("a number");
                }
            }
            "format" => {
                if !rule.as_str().is_some_and(|f| FORMATS.contains(&f)) {
                    return wrong("date, date-time or uri");
                }
            }
            other => {
                return Err(format!(
                    "{here}: {other} is not a rule this system enforces"
                ));
            }
        }
    }
    Ok(())
}

fn types_of(rule: &Value) -> Vec<&str> {
    match rule {
        Value::String(one) => vec![one.as_str()],
        // Something in the list that is no text makes the whole list wrong (checked at load).
        Value::Array(many) => many.iter().map(|t| t.as_str().unwrap_or("?")).collect(),
        _ => Vec::new(),
    }
}

// ----------------------------------------------------------------------------- a value

/// Every rule of `schema` that `value` breaks, the first [`MAX_PROBLEMS`]; empty when valid.
pub fn validate(schema: &Value, value: &Value) -> Vec<Problem> {
    let mut problems = Vec::new();
    if has_nul(value) {
        problems.push(Problem {
            at: String::new(),
            problem: "must hold no NUL character".into(),
        });
    }
    walk(schema, value, "", 0, &mut problems);
    problems
}

/// A NUL cannot be stored (PostgreSQL), wherever it stands.
fn has_nul(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains('\0'),
        Value::Array(list) => list.iter().any(has_nul),
        Value::Object(map) => map.iter().any(|(k, v)| k.contains('\0') || has_nul(v)),
        _ => false,
    }
}

fn is_type(value: &Value, name: &str) -> bool {
    match name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        // 3.0 is a whole number in JSON Schema.
        "integer" => {
            value.is_i64() || value.is_u64() || value.as_f64().is_some_and(|n| n.fract() == 0.0)
        }
        _ => false,
    }
}

/// JSON equality with numbers compared by value (1 equals 1.0).
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x == y || x.as_f64() == y.as_f64(),
        _ => a == b,
    }
}

fn walk(schema: &Value, value: &Value, at: &str, depth: usize, problems: &mut Vec<Problem>) {
    if problems.len() >= MAX_PROBLEMS {
        return;
    }
    macro_rules! say {
        ($problem:expr) => {{
            let problem: String = $problem;
            if problems.len() < MAX_PROBLEMS {
                problems.push(Problem {
                    at: at.to_string(),
                    problem,
                });
            }
        }};
    }
    if depth > MAX_DEPTH {
        say!("nests too deep".into());
        return;
    }
    let empty = Map::new();
    let schema = schema.as_object().unwrap_or(&empty);

    if let Some(rule) = schema.get("type") {
        let names = types_of(rule);
        if !names.iter().any(|name| is_type(value, name)) {
            // Nothing else about a value of the wrong type is worth saying.
            say!(format!("must be {}", names.join(" or ")));
            return;
        }
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.iter().any(|one| same(one, value))
    {
        let shown: Vec<String> = allowed.iter().take(20).map(Value::to_string).collect();
        say!(format!("must be one of {}", shown.join(", ")));
    }
    if let Some(only) = schema.get("const")
        && !same(only, value)
    {
        say!(format!("must be {only}"));
    }
    let size = |name: &str| schema.get(name).and_then(Value::as_u64);
    if let Some(text) = value.as_str() {
        let length = text.chars().count() as u64;
        if size("minLength").is_some_and(|least| length < least) {
            say!(match size("minLength") {
                Some(1) => "must not be empty".into(),
                least => format!("must have at least {} characters", least.unwrap_or(0)),
            });
        }
        if let Some(most) = size("maxLength").filter(|most| length > *most) {
            say!(format!("must have at most {most} characters"));
        }
        if let Some(format) = schema.get("format").and_then(Value::as_str)
            && let Some(problem) = format_problem(format, text)
        {
            say!(problem.into());
        }
    }
    if let Some(number) = value.as_f64() {
        let limit = |name: &str| schema.get(name).and_then(Value::as_f64);
        if let Some(least) = limit("minimum").filter(|least| number < *least) {
            say!(format!("must be {least} or more"));
        }
        if let Some(most) = limit("maximum").filter(|most| number > *most) {
            say!(format!("must be {most} or less"));
        }
        if let Some(least) = limit("exclusiveMinimum").filter(|least| number <= *least) {
            say!(format!("must be more than {least}"));
        }
        if let Some(most) = limit("exclusiveMaximum").filter(|most| number >= *most) {
            say!(format!("must be less than {most}"));
        }
    }
    if let Some(list) = value.as_array() {
        let length = list.len() as u64;
        if let Some(least) = size("minItems").filter(|least| length < *least) {
            say!(format!("must have at least {least} entries"));
        }
        if let Some(most) = size("maxItems").filter(|most| length > *most) {
            say!(format!("must have at most {most} entries"));
        }
        if let Some(inner) = schema.get("items") {
            for (index, entry) in list.iter().enumerate() {
                walk(inner, entry, &format!("{at}[{index}]"), depth + 1, problems);
            }
        }
    }
    if let Some(object) = value.as_object() {
        let properties = schema.get("properties").and_then(Value::as_object);
        for name in schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !object.contains_key(name) && problems.len() < MAX_PROBLEMS {
                problems.push(Problem {
                    at: join(at, name),
                    problem: "is missing".into(),
                });
            }
        }
        for (name, inner) in object {
            if let Some(rule) = properties.and_then(|p| p.get(name)) {
                walk(rule, inner, &join(at, name), depth + 1, problems);
                continue;
            }
            match schema.get("additionalProperties") {
                Some(Value::Bool(false)) => {
                    if problems.len() < MAX_PROBLEMS {
                        problems.push(Problem {
                            // The name came from outside: it may be long or hold anything.
                            at: join(
                                at,
                                &crate::text::shown(&name.chars().take(60).collect::<String>()),
                            ),
                            problem: "is not expected here".into(),
                        });
                    }
                }
                Some(rule @ Value::Object(_)) => {
                    walk(rule, inner, &join(at, name), depth + 1, problems);
                }
                _ => {}
            }
        }
    }
}

fn format_problem(format: &str, text: &str) -> Option<&'static str> {
    let ok = match format {
        "date" => is_date(text),
        "date-time" => {
            time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
                .is_ok()
        }
        // Written as the Engine writes it: what still needs a file is found by this text.
        FILE => uuid::Uuid::parse_str(text).is_ok_and(|id| id.to_string() == text),
        "uri" => reqwest::Url::parse(text)
            .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.has_host()),
        _ => false,
    };
    if ok {
        return None;
    }
    Some(match format {
        "date" => "must be a date like 2026-01-31",
        "date-time" => "must be a time like 2026-01-31T09:00:00Z",
        FILE => "must be the id of a file you uploaded",
        _ => "must be a web address (http or https)",
    })
}

/// `YYYY-MM-DD`, and a day that exists.
fn is_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<u16> {
        let part = text.get(range)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    let (Some(year), Some(month), Some(day)) = (digits(0..4), digits(5..7), digits(8..10)) else {
        return false;
    };
    time::Month::try_from(month as u8)
        .ok()
        .is_some_and(|m| time::Date::from_calendar_date(i32::from(year), m, day as u8).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn said(schema: Value, value: Value) -> String {
        check(&schema).expect("a schema of the subset");
        sentence(&validate(&schema, &value))
    }

    #[test]
    fn each_rule_is_enforced() {
        for (schema, good, bad, problem) in [
            (
                json!({"type": "string"}),
                json!("a"),
                json!(1),
                "must be string",
            ),
            (
                json!({"type": ["string", "null"]}),
                json!(null),
                json!(1),
                "must be string or null",
            ),
            (
                json!({"type": "integer"}),
                json!(3.0),
                json!(3.5),
                "must be integer",
            ),
            (
                json!({"enum": ["a", 1]}),
                json!(1.0),
                json!("b"),
                "must be one of \"a\", 1",
            ),
            (
                json!({"const": true}),
                json!(true),
                json!(false),
                "must be true",
            ),
            (
                json!({"minLength": 1}),
                json!("é"),
                json!(""),
                "must not be empty",
            ),
            (
                json!({"maxLength": 2}),
                json!("éé"),
                json!("ééé"),
                "must have at most 2 characters",
            ),
            (
                json!({"minimum": 0}),
                json!(0),
                json!(-1),
                "must be 0 or more",
            ),
            (
                json!({"maximum": 9}),
                json!(9),
                json!(10),
                "must be 9 or less",
            ),
            (
                json!({"exclusiveMinimum": 0}),
                json!(0.1),
                json!(0),
                "must be more than 0",
            ),
            (
                json!({"exclusiveMaximum": 1}),
                json!(0.9),
                json!(1),
                "must be less than 1",
            ),
            (
                json!({"minItems": 1}),
                json!([1]),
                json!([]),
                "must have at least 1 entries",
            ),
            (
                json!({"maxItems": 1}),
                json!([1]),
                json!([1, 2]),
                "must have at most 1 entries",
            ),
            (
                json!({"format": "date"}),
                json!("2028-02-29"),
                json!("2027-02-29"),
                "must be a date like 2026-01-31",
            ),
            (
                json!({"format": "date-time"}),
                json!("2026-01-31T09:00:00Z"),
                json!("2026-01-31"),
                "must be a time like 2026-01-31T09:00:00Z",
            ),
            (
                json!({"format": "uri"}),
                json!("https://a.example/x"),
                json!("javascript:alert(1)"),
                "must be a web address (http or https)",
            ),
        ] {
            assert_eq!(said(schema.clone(), good), "", "{schema}");
            assert_eq!(said(schema.clone(), bad), problem, "{schema}");
        }
    }

    #[test]
    fn places_are_named_and_values_never_are() {
        let schema = json!({
            "type": "object", "required": ["rows"], "additionalProperties": false,
            "properties": {"rows": {"type": "array", "items": {
                "type": "object", "required": ["price"],
                "properties": {"price": {"type": "number"}}}}}});
        assert_eq!(said(schema.clone(), json!({})), "rows: is missing");
        let text = said(
            schema,
            json!({"rows": [{"price": 1}, {"price": "SECRET"}, {}], "extra": "SECRET"}),
        );
        assert_eq!(
            text,
            "extra: is not expected here; rows[1].price: must be number; rows[2].price: is missing"
        );
    }

    #[test]
    fn dates_of_odd_shapes_are_refused_without_a_panic() {
        for bad in [
            "",
            "2026-1-31",
            "2026-13-01",
            "2026-00-10",
            "+026-01-01",
            "2026-01-3é",
            "ééééé",
        ] {
            assert_eq!(
                validate(&json!({"format": "date"}), &json!(bad)).len(),
                1,
                "{bad}"
            );
        }
    }

    #[test]
    fn a_schema_beyond_the_subset_is_refused() {
        for bad in [
            json!([]),
            json!({"pattern": "^a"}),
            json!({"type": "text"}),
            json!({"type": ["string", 3]}),
            json!({"type": []}),
            json!({"required": ["a"]}),
            json!({"properties": {"a": {"oneOf": []}}}),
            json!({"items": {"$ref": "#/x"}}),
            json!({"enum": []}),
            json!({"minLength": -1}),
            json!({"format": "email"}),
        ] {
            assert!(check(&bad).is_err(), "{bad}");
        }
        let mut deep = json!({"type": "string"});
        for _ in 0..30 {
            deep = json!({"items": deep});
        }
        assert!(check(&deep).is_err());
    }

    #[test]
    fn a_wrong_value_never_floods_the_answer() {
        let schema = json!({"items": {"type": "string"}});
        let many: Vec<u8> = vec![1; 500];
        assert_eq!(validate(&schema, &json!(many)).len(), MAX_PROBLEMS);
    }
}
