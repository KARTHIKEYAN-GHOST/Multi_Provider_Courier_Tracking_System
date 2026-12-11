//! Reading a manifest: from text (the Engine's embedded copy) or from a task directory
//! with the files its v3 blocks refer to (charter, lifecycle state, path inventory,
//! transport ledger).

use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use super::manifest::Manifest;
use super::rules::{Context, PluginNames, validate};
use super::strict::check_no_duplicate_keys;
use super::{ConfigFault, Fault};

/// Parses a manifest: valid JSON, no repeated key anywhere, the shape of the schema. The
/// rules are not run here; see [`load_str`].
pub fn parse(text: &str) -> Result<Manifest, ConfigFault> {
    check_no_duplicate_keys(text)
        .map_err(|e| ConfigFault::single(0, "task.json", e.to_string()))?;
    serde_json::from_str::<Manifest>(text)
        .map_err(|e| ConfigFault::single(0, "task.json", e.to_string()))
}

/// Parses and validates a manifest with the given context.
pub fn load_str(text: &str, cx: &Context) -> Result<Manifest, ConfigFault> {
    let m = parse(text)?;
    validate(&m, cx)?;
    Ok(m)
}

/// A reference to a file of the task, as a path inside `dir`. `tasks/<id>/` at the start is
/// the task directory itself; a `#fragment` names a field and is dropped. A reference to a
/// runtime location (`<RUNTIME_DIR>/…`) is not a file of the task: `Ok(None)`. A reference
/// that leaves the task directory is refused.
pub fn resolve_ref(dir: &Path, task_id: &str, reference: &str) -> Result<Option<PathBuf>, Fault> {
    let path = reference.split('#').next().unwrap_or_default();
    if path.starts_with('<') {
        return Ok(None);
    }
    let prefix = format!("tasks/{task_id}/");
    let inside = path.strip_prefix(&prefix).unwrap_or(path);
    let rel = Path::new(inside);
    let escapes = inside.is_empty()
        || rel.is_absolute()
        || rel.components().any(|c| !matches!(c, Component::Normal(_)));
    if escapes {
        return Err(Fault {
            rule: 0,
            at: reference.to_string(),
            message: "a reference must name a file inside the task directory".into(),
        });
    }
    Ok(Some(dir.join(rel)))
}

fn read_json(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    check_no_duplicate_keys(&text).ok()?;
    serde_json::from_str(&text).ok()
}

/// Reads `dir/task.json` and the files it refers to, then runs every rule. Returns the
/// manifest and the context the rules ran with.
pub fn load_dir(
    dir: &Path,
    plugin: Option<PluginNames>,
    agent_privilege_separated: bool,
) -> Result<(Manifest, Context), ConfigFault> {
    let text = std::fs::read_to_string(dir.join("task.json"))
        .map_err(|e| ConfigFault::single(0, "task.json", format!("cannot be read: {e}")))?;
    let m = parse(&text)?;
    let mut cx = Context {
        plugin,
        agent_privilege_separated,
        ..Context::default()
    };
    let mut faults = Vec::new();
    let mut read = |reference: &str| -> Option<Value> {
        match resolve_ref(dir, &m.id, reference) {
            Ok(Some(path)) => read_json(&path),
            Ok(None) => None,
            Err(f) => {
                faults.push(f);
                None
            }
        }
    };
    if let Some(l) = &m.lifecycle {
        cx.charter = read(&l.charter_ref);
        cx.path_inventory = read(&l.path_inventory_ref);
        cx.lifecycle_state = read(l.state_ref.as_deref().unwrap_or("lifecycle.json"));
    }
    if cx.charter.is_none()
        && let Some(r) = m
            .transport_policy
            .as_ref()
            .and_then(|p| p.terms_confirmed_ref.as_deref())
    {
        cx.charter = read(r);
    }
    if cx.path_inventory.is_none() && m.stages.values().any(|s| !s.path_ids.is_empty()) {
        cx.path_inventory = read("path-inventory.json");
    }
    let ledger = dir.join("index").join("transport.jsonl");
    if let Ok(text) = std::fs::read_to_string(&ledger) {
        for (n, line) in text
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.trim().is_empty())
        {
            match serde_json::from_str::<Value>(line) {
                Ok(v) => cx.transport_ledger.push(v),
                Err(_) => faults.push(Fault {
                    rule: 12,
                    at: format!("index/transport.jsonl line {}", n + 1),
                    message: "is not JSON; the ledger cannot be trusted".into(),
                }),
            }
        }
    }
    if let Err(mut e) = validate(&m, &cx) {
        faults.append(&mut e.faults);
    }
    if faults.is_empty() {
        Ok((m, cx))
    } else {
        faults.sort();
        faults.dedup();
        Err(ConfigFault { faults })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_stay_inside_the_task() {
        let dir = Path::new("/t/demo-task");
        let ok = |r| resolve_ref(dir, "demo-task", r).unwrap();
        assert_eq!(
            ok("tasks/demo-task/charter.json"),
            Some(dir.join("charter.json"))
        );
        assert_eq!(
            ok("charter.json#termsConfirmed"),
            Some(dir.join("charter.json"))
        );
        assert_eq!(ok("index/x.json"), Some(dir.join("index/x.json")));
        assert_eq!(ok("<RUNTIME_DIR>/allowlist.json"), None);
        for bad in [
            "../x.json",
            "/etc/passwd",
            "tasks/demo-task/../../x",
            "./x.json",
            "",
            "#x",
            "tasks/demo-task/",
        ] {
            assert!(resolve_ref(dir, "demo-task", bad).is_err(), "{bad}");
        }
    }
}
