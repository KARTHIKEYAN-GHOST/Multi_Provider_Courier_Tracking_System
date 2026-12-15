//! The telemetry registry (`contracts/telemetry/v1/registry.json`): every event type, the
//! writers allowed to emit it and the only fields its data may hold. The same file is turned
//! into JSON Schemas by the contract tests; `contracts/telemetry/v1/vectors.json` holds the
//! cases both checks must agree on (`tests/telemetry.rs`).
//!
//! Patterns are checked by hand (no regex engine in the binary); each function below says the
//! pattern of `kindPatterns` it implements.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde_json::{Map, Value};

const REGISTRY_JSON: &str = include_str!("../../../contracts/telemetry/v1/registry.json");

/// The parsed registry, read once.
pub fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        Registry::parse(REGISTRY_JSON).expect("contracts/telemetry/v1/registry.json is invalid")
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Enum(Vec<String>),
    Integer { min: i64 },
    Boolean,
    Timestamp,
    Uuid,
    Digest,
    Ref { prefix: String },
    Name,
    RefMap,
}

#[derive(Debug, Clone)]
pub struct Field {
    pub kind: Kind,
    pub nullable: bool,
    pub missing_ok: bool,
    /// Added after events were first written (DAF Phase 11): those events may lack it.
    pub absent_ok: bool,
}

#[derive(Debug, Clone)]
pub struct EventSpec {
    pub writers: Vec<String>,
    pub tier: String,
    pub run: bool,
    pub stage: bool,
    pub data: BTreeMap<String, Field>,
}

#[derive(Debug)]
pub struct Registry {
    pub missing_reasons: Vec<String>,
    pub writers: Vec<String>,
    pub lifecycle_phases: Vec<String>,
    pub transports: Vec<String>,
    pub tasks: BTreeMap<String, Vec<String>>,
    pub error_codes: Vec<String>,
    pub max_line_bytes: usize,
    pub refmap_max_keys: usize,
    pub envelope_keys: Vec<String>,
    pub events: BTreeMap<String, EventSpec>,
}

fn strings(value: &Value) -> Result<Vec<String>, String> {
    value
        .as_array()
        .ok_or("expected an array")?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| "expected strings".to_string())
        })
        .collect()
}

impl Registry {
    pub fn parse(text: &str) -> Result<Registry, String> {
        let root: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let error_codes = strings(&root["errorCodes"])?;
        let mut tasks = BTreeMap::new();
        for (task, spec) in root["tasks"].as_object().ok_or("tasks")? {
            tasks.insert(task.clone(), strings(&spec["stages"])?);
        }
        let mut events = BTreeMap::new();
        for (name, spec) in root["events"].as_object().ok_or("events")? {
            let mut data = BTreeMap::new();
            for (field, f) in spec["data"].as_object().ok_or("data")? {
                let kind = match f["kind"].as_str().ok_or("kind")? {
                    "enum" => Kind::Enum(match &f["values"] {
                        Value::String(list) => strings(&root[list.as_str()])?,
                        values => strings(values)?,
                    }),
                    "integer" => Kind::Integer {
                        min: f["min"].as_i64().unwrap_or(0),
                    },
                    "boolean" => Kind::Boolean,
                    "timestamp" => Kind::Timestamp,
                    "uuid" => Kind::Uuid,
                    "digest" => Kind::Digest,
                    "ref" => Kind::Ref {
                        prefix: f["prefix"].as_str().ok_or("prefix")?.to_string(),
                    },
                    "name" => Kind::Name,
                    "refmap" => Kind::RefMap,
                    other => return Err(format!("{name}.{field}: unknown kind {other}")),
                };
                data.insert(
                    field.clone(),
                    Field {
                        kind,
                        nullable: f["nullable"].as_bool().unwrap_or(false),
                        missing_ok: f["missingOk"].as_bool().unwrap_or(false),
                        absent_ok: f["absentOk"].as_bool().unwrap_or(false),
                    },
                );
            }
            events.insert(
                name.clone(),
                EventSpec {
                    writers: strings(&spec["writers"])?,
                    tier: spec["tier"].as_str().ok_or("tier")?.to_string(),
                    run: spec["run"].as_bool().ok_or("run")?,
                    stage: spec["stage"].as_bool().unwrap_or(false),
                    data,
                },
            );
        }
        Ok(Registry {
            missing_reasons: strings(&root["missingReasons"])?,
            writers: strings(&root["writers"])?,
            lifecycle_phases: strings(&root["lifecyclePhases"])?,
            transports: strings(&root["transports"])?,
            tasks,
            error_codes,
            max_line_bytes: root["maxLineBytes"].as_u64().ok_or("maxLineBytes")? as usize,
            refmap_max_keys: root["kindPatterns"]["refmapMaxKeys"]
                .as_u64()
                .ok_or("refmapMaxKeys")? as usize,
            envelope_keys: strings(&root["envelope"]["keys"])?,
            events,
        })
    }

    /// Every reason `event` breaks the registry; empty when it is a valid event line.
    pub fn problems(&self, event: &Value) -> Vec<String> {
        let mut found = Vec::new();
        let Some(object) = event.as_object() else {
            return vec!["not an object".into()];
        };
        let Some(spec) = object
            .get("type")
            .and_then(Value::as_str)
            .and_then(|t| self.events.get(t))
        else {
            return vec![format!("unregistered type {:?}", object.get("type"))];
        };
        let keys: BTreeSet<&str> = object.keys().map(String::as_str).collect();
        let expected: BTreeSet<&str> = self.envelope_keys.iter().map(String::as_str).collect();
        for extra in keys.difference(&expected) {
            found.push(format!("unregistered envelope key {extra}"));
        }
        for absent in expected.difference(&keys) {
            found.push(format!("missing envelope key {absent}"));
        }
        let get = |key: &str| object.get(key).unwrap_or(&Value::Null);
        if get("v") != &Value::from(1) {
            found.push("v must be 1".into());
        }
        check(&mut found, "id", get("id"), is_uuid);
        check(&mut found, "at", get("at"), is_timestamp);
        match get("writer").as_str() {
            Some(w) if spec.writers.iter().any(|x| x == w) => {}
            _ => found.push("writer not allowed for this type".into()),
        }
        if !is_integer_at_least(get("seq"), 1) {
            found.push("seq must be an integer >= 1".into());
        }
        let task = get("taskId").as_str().and_then(|t| self.tasks.get(t));
        if task.is_none() {
            found.push("unknown taskId".into());
        }
        if !one_of(get("lifecyclePhase"), &self.lifecycle_phases) {
            found.push("unknown lifecyclePhase".into());
        }
        for (key, test) in [
            ("scriptDigest", is_digest as fn(&str) -> bool),
            ("taskVersion", is_name),
            ("envDigest", is_digest),
        ] {
            let value = get(key);
            if !(value.as_str().is_some_and(test) || self.is_missing(value)) {
                found.push(format!("{key} is neither valid nor missing"));
            }
        }
        if spec.run {
            check(&mut found, "runId", get("runId"), is_uuid);
            check(&mut found, "launchId", get("launchId"), is_uuid);
            if !is_integer_at_least(get("monoMs"), 0) {
                found.push("monoMs must be an integer >= 0".into());
            }
            if !is_integer_at_least(get("attempt"), 1) {
                found.push("attempt must be an integer >= 1".into());
            }
        } else {
            for key in ["runId", "launchId", "monoMs", "attempt"] {
                if !get(key).is_null() {
                    found.push(format!("{key} must be null outside a run"));
                }
            }
        }
        if spec.stage {
            match (get("stage").as_str(), task) {
                (Some(stage), Some(stages)) if stages.iter().any(|s| s == stage) => {}
                _ => found.push("stage is not a stage of the task".into()),
            }
            let transport = get("transport");
            if !(transport.is_null() || one_of(transport, &self.transports)) {
                found.push("unknown transport".into());
            }
        } else {
            for key in ["stage", "transport"] {
                if !get(key).is_null() {
                    found.push(format!("{key} must be null on this type"));
                }
            }
        }
        if !get("step").is_null() {
            found.push("step must be null".into());
        }
        match get("data").as_object() {
            Some(data) => found.extend(self.data_problems(spec, data)),
            None => found.push("data must be an object".into()),
        }
        if canonical_line(event).len() > self.max_line_bytes {
            found.push("line longer than maxLineBytes".into());
        }
        found
    }

    /// Every reason `data` is not exactly the registered data of `spec`.
    pub fn data_problems(&self, spec: &EventSpec, data: &Map<String, Value>) -> Vec<String> {
        let mut found = Vec::new();
        for key in data.keys() {
            if !spec.data.contains_key(key) {
                found.push(format!("unregistered data field {key}"));
            }
        }
        for (name, field) in &spec.data {
            match data.get(name) {
                None if field.absent_ok => {}
                None => found.push(format!("missing data field {name}")),
                Some(value) if !self.field_ok(field, value) => {
                    found.push(format!("data field {name} is not a valid {:?}", field.kind))
                }
                Some(_) => {}
            }
        }
        found
    }

    pub fn field_ok(&self, field: &Field, value: &Value) -> bool {
        if value.is_null() {
            return field.nullable;
        }
        if self.is_missing(value) {
            return field.missing_ok;
        }
        match &field.kind {
            Kind::Enum(values) => one_of(value, values),
            Kind::Integer { min } => is_integer_at_least(value, *min),
            Kind::Boolean => value.is_boolean(),
            Kind::Timestamp => value.as_str().is_some_and(is_timestamp),
            Kind::Uuid => value.as_str().is_some_and(is_uuid),
            Kind::Digest => value.as_str().is_some_and(is_digest),
            Kind::Name => value.as_str().is_some_and(is_name),
            Kind::Ref { prefix } => value.as_str().is_some_and(|s| {
                s.strip_prefix(prefix.as_str())
                    .and_then(|rest| rest.strip_prefix(':'))
                    .is_some_and(is_ref_value)
            }),
            Kind::RefMap => value.as_object().is_some_and(|map| {
                map.len() <= self.refmap_max_keys
                    && map
                        .iter()
                        .all(|(k, v)| is_refmap_key(k) && v.as_str().is_some_and(is_refmap_value))
            }),
        }
    }

    /// `{"missing": <registered reason>}` and nothing else.
    pub fn is_missing(&self, value: &Value) -> bool {
        value.as_object().is_some_and(|map| {
            map.len() == 1
                && map
                    .get("missing")
                    .is_some_and(|r| one_of(r, &self.missing_reasons))
        })
    }
}

fn check(found: &mut Vec<String>, key: &str, value: &Value, test: fn(&str) -> bool) {
    if !value.as_str().is_some_and(test) {
        found.push(format!("{key} is not valid"));
    }
}

fn one_of(value: &Value, values: &[String]) -> bool {
    value
        .as_str()
        .is_some_and(|s| values.iter().any(|v| v == s))
}

/// A JSON integer (not a float, not a boolean) of at least `min`.
fn is_integer_at_least(value: &Value, min: i64) -> bool {
    match value {
        Value::Number(n) if n.is_i64() || n.is_u64() => n.as_i64().map_or(n.is_u64(), |i| i >= min),
        _ => false,
    }
}

fn all_bytes(s: &str, test: impl Fn(u8) -> bool) -> bool {
    s.bytes().all(test)
}

fn is_lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

/// `^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]{1,9})?Z$`
pub fn is_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 20 || b[b.len() - 1] != b'Z' {
        return false;
    }
    let shape = b"0000-00-00T00:00:00";
    let head_ok = b[..19].iter().zip(shape).all(|(c, want)| match want {
        b'0' => c.is_ascii_digit(),
        other => c == other,
    });
    let tail = &b[19..b.len() - 1];
    head_ok
        && (tail.is_empty()
            || (tail[0] == b'.'
                && (2..=10).contains(&tail.len())
                && tail[1..].iter().all(u8::is_ascii_digit)))
}

/// `^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$`
pub fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, &c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => is_lower_hex(c),
        })
}

/// `^sha256:[0-9a-f]{12}$`
pub fn is_digest(s: &str) -> bool {
    s.strip_prefix("sha256:")
        .is_some_and(|hex| hex.len() == 12 && all_bytes(hex, is_lower_hex))
}

/// `^[A-Za-z0-9][A-Za-z0-9_.:+-]{0,63}$`
pub fn is_name(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=64).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && all_bytes(s, |c| c.is_ascii_alphanumeric() || b"_.:+-".contains(&c))
}

/// `^[a-z0-9][a-z0-9_.-]{0,79}$` (after `<prefix>:`)
fn is_ref_value(s: &str) -> bool {
    let b = s.as_bytes();
    let small = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    (1..=80).contains(&b.len()) && small(b[0]) && all_bytes(s, |c| small(c) || b"_.-".contains(&c))
}

/// `^[a-z][A-Za-z]{0,31}$`
fn is_refmap_key(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=32).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && all_bytes(s, |c| c.is_ascii_alphabetic())
}

/// `^[A-Za-z0-9][A-Za-z0-9_.:-]{0,79}$`
pub fn is_refmap_value(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=80).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && all_bytes(s, |c| c.is_ascii_alphanumeric() || b"_.:-".contains(&c))
}

/// The exact line a writer appends: keys sorted at every level, no spaces. Written by hand so
/// the bytes never depend on how serde_json happens to order a map.
pub fn canonical_line(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                write_canonical(&map[key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_registry_parses() {
        let r = registry();
        assert!(r.events.contains_key("run.started"));
        assert_eq!(r.tasks["courier-tracking"][0], "queue");
    }

    #[test]
    fn integers_are_not_floats_or_booleans() {
        assert!(is_integer_at_least(&json!(3), 1));
        assert!(!is_integer_at_least(&json!(0), 1));
        assert!(!is_integer_at_least(&json!(1.0), 0));
        assert!(!is_integer_at_least(&json!(true), 0));
        assert!(!is_integer_at_least(&json!("1"), 0));
        assert!(is_integer_at_least(&json!(u64::MAX), 0));
    }

    #[test]
    fn hand_written_patterns_match_their_regexes() {
        assert!(is_timestamp("2026-12-10T09:00:01Z"));
        assert!(is_timestamp("2026-12-10T09:00:01.123456789Z"));
        assert!(!is_timestamp("2026-12-10T09:00:01.Z"));
        assert!(!is_timestamp("2026-12-10T09:00:01.1234567890Z"));
        assert!(!is_timestamp("2026-12-10 09:00:01Z"));
        assert!(!is_timestamp("2026-12-10T09:00:01Z\n"));
        assert!(is_name("17.12") && is_name("7.0.0-44-generic") && !is_name("") && !is_name("-x"));
        assert!(is_name(&"a".repeat(64)) && !is_name(&"a".repeat(65)));
        assert!(is_ref_value("demo_site.1-x") && !is_ref_value("Demo") && !is_ref_value("_x"));
        assert!(is_refmap_key("stage") && is_refmap_key("lastGood") && !is_refmap_key("Stage"));
        assert!(is_refmap_value("sha256:0123") && !is_refmap_value("a b"));
    }

    #[test]
    fn canonical_lines_sort_keys_at_every_level() {
        let value = json!({"b": 1, "a": {"d": [true, null], "c": "x\"y"}});
        assert_eq!(
            canonical_line(&value),
            r#"{"a":{"c":"x\"y","d":[true,null]},"b":1}"#
        );
    }
}
