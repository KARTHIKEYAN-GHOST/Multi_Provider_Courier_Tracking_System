//! DAF Phase 12 (spec 12 §2): the charter a courier task starts from, checked by gate G0.
//!
//! The owner signs a short JSON document; later gates and the exploration stance are read from
//! it. It names things (functions, inputs, data classes, origins) and never holds a value of
//! anyone: a field this module does not know is refused, and who signed it and when are written
//! by the Engine from the caller, never taken from the document.

use serde_json::{Map, Value, json};

/// The document's fields, all required (the signature's own fields are the Engine's).
const FIELDS: [&str; 15] = [
    "schemaVersion",
    "taskId",
    "goal",
    "requestTypes",
    "riskClass",
    "concurrency",
    "irreversibleActions",
    "neverTouch",
    "humanInputs",
    "dataClasses",
    "allowedOrigins",
    "explorationStance",
    "allowDirectTransport",
    "termsConfirmed",
    "officialChannelCheck",
];
const MAX_LIST: usize = 30;
/// The stored document's limit (migration 0089).
const MAX_BYTES: usize = 32_768;

type Problem = (&'static str, String);

fn bad(field: &'static str, why: &str) -> Problem {
    (field, why.to_string())
}

/// A lowercase name, such as `otp_submit`.
fn is_name(text: &str) -> bool {
    text.len() <= 64
        && text.starts_with(|c: char| c.is_ascii_lowercase())
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn sentence(value: &Value, max: usize) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty() && t.chars().count() <= max && !t.chars().any(char::is_control))
}

fn names(doc: &Map<String, Value>, field: &'static str, at_least: usize) -> Result<Value, Problem> {
    let list = doc[field]
        .as_array()
        .filter(|l| (at_least..=MAX_LIST).contains(&l.len()))
        .ok_or_else(|| bad(field, &format!("a list of {at_least} to {MAX_LIST} names")))?;
    let mut seen: Vec<&str> = Vec::new();
    for item in list {
        match item.as_str() {
            Some(name) if is_name(name) && !seen.contains(&name) => seen.push(name),
            _ => return Err(bad(field, "lowercase names, each once")),
        }
    }
    Ok(json!(seen))
}

/// `https://host[:port]` (or `http://`), nothing after it.
fn is_origin(text: &str) -> bool {
    let Some(rest) = text
        .strip_prefix("https://")
        .or_else(|| text.strip_prefix("http://"))
    else {
        return false;
    };
    let (host, port) = match rest.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (rest, None),
    };
    !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        && port.is_none_or(|p| p.parse::<u16>().is_ok_and(|n| n > 0))
}

fn one_of(
    doc: &Map<String, Value>,
    field: &'static str,
    allowed: &[&str],
) -> Result<Value, Problem> {
    match doc[field].as_str() {
        Some(text) if allowed.contains(&text) => Ok(json!(text)),
        _ => Err(bad(field, &allowed.join(", "))),
    }
}

/// Checks the owner's document for task `key` of risk class `risk`. Returns the charter as it is
/// kept (without its signature), or the first field that is missing or wrong.
pub fn check(doc: &Value, key: &str, risk: &str) -> Result<Value, Problem> {
    let Some(doc) = doc.as_object() else {
        return Err(bad("charter", "a JSON object"));
    };
    for field in FIELDS.iter().chain(&["credentialsStoredVia"]) {
        if !doc.contains_key(*field) {
            return Err(("charter", format!("{field} is missing")));
        }
    }
    // A template's own signature fields are allowed and ignored.
    if let Some(unknown) = doc.keys().find(|k| {
        !FIELDS.contains(&k.as_str())
            && !["credentialsStoredVia", "approvedBy", "approvedAt"].contains(&k.as_str())
    }) {
        let shown: String = unknown.chars().take(40).collect();
        return Err(("charter", format!("unknown field {shown}")));
    }
    if doc["schemaVersion"] != 1 {
        return Err(bad("schemaVersion", "1"));
    }
    if doc["taskId"] != key {
        return Err(bad("taskId", "the courier's key"));
    }
    if doc["riskClass"] != risk {
        return Err(("riskClass", format!("the task was proposed as {risk}")));
    }
    let goal = sentence(&doc["goal"], 500).ok_or_else(|| bad("goal", "1 to 500 characters"))?;

    let mut classes = Map::new();
    let given = doc["dataClasses"]
        .as_object()
        .filter(|o| (1..=10).contains(&o.len()))
        .ok_or_else(|| bad("dataClasses", "1 to 10 classes, each a list of names"))?;
    for (class, _) in given {
        if !is_name(class) {
            return Err(bad("dataClasses", "lowercase class names"));
        }
        let list = given[class]
            .as_array()
            .filter(|l| l.len() <= MAX_LIST && l.iter().all(|n| n.as_str().is_some_and(is_name)))
            .ok_or_else(|| bad("dataClasses", "each class is a list of lowercase names"))?;
        classes.insert(class.clone(), json!(list));
    }

    let origins = doc["allowedOrigins"]
        .as_array()
        .filter(|l| {
            (1..=MAX_LIST).contains(&l.len()) && l.iter().all(|o| o.as_str().is_some_and(is_origin))
        })
        .ok_or_else(|| bad("allowedOrigins", "1 to 30 origins such as https://host"))?;
    let direct = doc["allowDirectTransport"]
        .as_bool()
        .ok_or_else(|| bad("allowDirectTransport", "true or false"))?;
    let terms = sentence(&doc["termsConfirmed"]["note"], 500).ok_or_else(|| {
        bad(
            "termsConfirmed",
            "a note: why automated access is acceptable under the terms",
        )
    })?;
    let channel = &doc["officialChannelCheck"];
    let result = channel["result"]
        .as_str()
        .filter(|r| ["none_available", "requested", "available"].contains(r));
    let (Some(result), Some(true)) = (result, channel["done"].as_bool()) else {
        return Err(bad(
            "officialChannelCheck",
            "done: true and a result (none_available, requested or available)",
        ));
    };
    let note = match &channel["note"] {
        Value::Null => "",
        given => sentence(given, 500)
            .ok_or_else(|| bad("officialChannelCheck", "a note of up to 500 characters"))?,
    };

    let kept = json!({
        "schemaVersion": 1,
        "taskId": key,
        "goal": goal,
        "requestTypes": names(doc, "requestTypes", 1)?,
        "riskClass": risk,
        "concurrency": one_of(doc, "concurrency", &["parallel_safe", "single_session"])?,
        "irreversibleActions": names(doc, "irreversibleActions", 0)?,
        "neverTouch": names(doc, "neverTouch", 0)?,
        "humanInputs": names(doc, "humanInputs", 0)?,
        "dataClasses": classes,
        "allowedOrigins": origins,
        "explorationStance": one_of(doc, "explorationStance", &["none", "ask", "budgeted"])?,
        "allowDirectTransport": direct,
        "termsConfirmed": {"note": terms},
        "officialChannelCheck": {"done": true, "result": result, "note": note},
        "credentialsStoredVia":
            one_of(doc, "credentialsStoredVia", &["masked_host_helper", "not_needed"])?,
    });
    // The database writes a space after each comma and colon.
    let text = kept.to_string();
    if text.len() + text.matches([',', ':']).count() > MAX_BYTES {
        return Err(("charter", "too long: at most 32 KB".into()));
    }
    Ok(kept)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn sample(key: &str, risk: &str) -> Value {
        json!({
            "schemaVersion": 1, "taskId": key, "goal": "Read a shipment's events.",
            "requestTypes": ["track"], "riskClass": risk, "concurrency": "parallel_safe",
            "irreversibleActions": ["otp_submit"], "neverTouch": ["profile"],
            "humanInputs": ["otp"], "dataClasses": {"personal": ["receiver_name"], "secret": []},
            "allowedOrigins": ["https://courier.example"], "explorationStance": "ask",
            "allowDirectTransport": false,
            "termsConfirmed": {"by": "principal:owner", "note": "Public tracking page."},
            "officialChannelCheck": {"done": true, "result": "none_available"},
            "credentialsStoredVia": "not_needed", "approvedBy": "someone else"
        })
    }

    #[test]
    fn a_complete_charter_is_kept_without_the_signature_it_claims() {
        let kept = check(&sample("acme", "B"), "acme", "B").unwrap();
        assert_eq!(kept["requestTypes"], json!(["track"]));
        assert!(kept.get("approvedBy").is_none());
        assert_eq!(
            kept["termsConfirmed"],
            json!({"note": "Public tracking page."})
        );
    }

    #[test]
    fn a_charter_too_long_to_store_is_refused() {
        let mut doc = sample("demosite", "B");
        let long: Vec<String> = (0..30)
            .map(|n| format!("n{n:02}{}", "a".repeat(61)))
            .collect();
        for field in ["irreversibleActions", "neverTouch", "humanInputs"] {
            doc[field] = json!(long);
        }
        let mut classes = Map::new();
        for n in 0..10 {
            classes.insert(format!("{}{n}", "c".repeat(30)), json!(long));
        }
        doc["dataClasses"] = Value::Object(classes);
        let origins: Vec<String> = (0..30)
            .map(|n| {
                format!(
                    "https://{}{n:02}.example",
                    format!("{}.", "o".repeat(60)).repeat(3)
                )
            })
            .collect();
        doc["allowedOrigins"] = json!(origins);
        let (field, why) = check(&doc, "demosite", "B").unwrap_err();
        assert_eq!(
            (field, why.contains("too long")),
            ("charter", true),
            "{why}"
        );
    }

    #[test]
    fn the_template_in_the_docs_is_a_charter_that_passes() {
        // Read, not embedded: the Engine's image does not hold the docs.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/charter.example.json");
        let template: Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        check(&template, "demosite", "B").unwrap();
    }

    #[test]
    fn every_field_is_required_and_checked() {
        for field in FIELDS.iter().chain(&["credentialsStoredVia"]) {
            let mut doc = sample("acme", "B");
            doc.as_object_mut().unwrap().remove(*field);
            let (_, why) = check(&doc, "acme", "B").unwrap_err();
            assert_eq!(why, format!("{field} is missing"));
        }
        for (field, wrong) in [
            ("schemaVersion", json!(2)),
            ("taskId", json!("other")),
            ("goal", json!(" ")),
            ("requestTypes", json!([])),
            ("requestTypes", json!(["track", "track"])),
            ("riskClass", json!("A")),
            ("concurrency", json!("many")),
            ("irreversibleActions", json!(["Pay now"])),
            ("neverTouch", json!("payments")),
            ("dataClasses", json!({})),
            ("dataClasses", json!({"secret": "otp"})),
            ("allowedOrigins", json!(["https://courier.example/track"])),
            ("allowedOrigins", json!(["https://user@courier.example"])),
            ("allowedOrigins", json!(["https://courier.example:0"])),
            ("explorationStance", json!("free")),
            ("allowDirectTransport", json!("no")),
            ("termsConfirmed", json!({})),
            (
                "officialChannelCheck",
                json!({"done": false, "result": "requested"}),
            ),
            ("officialChannelCheck", json!({"done": true})),
            ("credentialsStoredVia", json!("chat")),
        ] {
            let mut doc = sample("acme", "B");
            doc[field] = wrong.clone();
            let (at, _) = check(&doc, "acme", "B").unwrap_err();
            assert_eq!(at, field, "{wrong}");
        }
        let mut doc = sample("acme", "B");
        doc["password"] = json!("x");
        assert_eq!(check(&doc, "acme", "B").unwrap_err().0, "charter");
        assert!(check(&json!([]), "acme", "B").is_err());
    }
}
