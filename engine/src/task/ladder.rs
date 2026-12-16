//! What the transport ladder needs to know of a task's steps (DAF Phase 16, spec 14 §2.1, §6.3).
//!
//! A courier's lookup is described by the one courier manifest. A general task has its own: what
//! it says of each step is kept with its definition (`providers.task_definition`), so whoever
//! plans or mines a run reads the rules of that run's own task.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::manifest::{Manifest, RiskClass, TransportKind};

/// Equal shadow runs before a step is promotable.
pub const SHADOW_EQUAL: i32 = 10;
/// The same for a task of risk class A, which may ask for fewer.
const SHADOW_EQUAL_CLASS_A: i32 = 5;
/// Different inputs those runs must have had.
pub const PARAM_SETS: i32 = 2;
/// Primary runs without a fallback before a step is promoted.
pub const PRIMARY_RUNS: i32 = 10;
/// Every n-th run of a promoted step uses the browser.
pub const KEEPALIVE_EVERY: i32 = 10;
/// How long a cheaper way may take, when the task does not say.
const BUDGET_MS: u64 = 3_000;

/// A step that may leave the browser.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepRules {
    /// The rungs above the browser it may use, lowest first; never empty.
    pub rungs: Vec<TransportKind>,
    pub read_only: bool,
    pub sequence_neutral: bool,
    pub budget_ms: u64,
    pub shadow_required: i32,
    pub param_sets: i32,
    pub primary_runs: i32,
    pub keepalive_every: i32,
}

/// By stage and step; `None`: the step stays on the browser. The step `*` stands for the steps
/// of a stage that declares a transport itself.
pub type Stored = BTreeMap<String, BTreeMap<String, Option<StepRules>>>;

const ANY_STEP: &str = "*";

/// A step's rules, or why it stays on the browser.
pub fn rules(m: &Manifest, stage: &str, step: &str) -> Result<StepRules, &'static str> {
    let s = m.stages.get(stage).ok_or("unknown_stage")?;
    if s.human_input.is_some() {
        return Err("human_input");
    }
    let never_probe = m
        .transport_policy
        .iter()
        .any(|p| p.never_probe.iter().any(|n| n == stage));
    if never_probe {
        return Err("never_probe");
    }
    let st = s.steps.get(step);
    if st.is_some_and(|st| st.irreversible) || s.irreversible {
        return Err("irreversible");
    }
    let t = st
        .and_then(|st| st.transport.as_ref())
        .or(s.transport.as_ref())
        .ok_or("not_declared")?;
    let mut rungs: Vec<TransportKind> = t
        .allowed
        .iter()
        .copied()
        .filter(|r| *r != TransportKind::Browser)
        .filter(|r| t.max_transport.is_none_or(|max| *r <= max))
        .filter(|r| *r != TransportKind::Direct || t.never_direct != Some(true))
        .collect();
    rungs.sort_unstable();
    rungs.dedup();
    if rungs.is_empty() {
        return Err("not_allowed");
    }
    let read_only = t.properties.as_ref().and_then(|p| p.read_only) == Some(true);
    if !read_only {
        // A comparison does the step a second time (14 §5): only what sends nothing is left.
        rungs.retain(|r| *r == TransportKind::HybridTap);
        if rungs.is_empty() {
            return Err("not_read_only");
        }
    }
    // A request without inputs is always the same one: there is no second input to wait for.
    let mut requests = m
        .request_types
        .values()
        .filter(|r| r.path.iter().any(|s| s == stage));
    let always_the_same = requests.clone().next().is_some()
        && requests.all(|r| {
            r.parameters.get("type").and_then(Value::as_str) == Some("object")
                && r.parameters
                    .get("properties")
                    .is_none_or(|p| p.as_object().is_some_and(|p| p.is_empty()))
        });
    let least_sets = if always_the_same { 1 } else { PARAM_SETS };
    let asked = |name: &str| {
        t.promotion
            .as_ref()
            .and_then(|p| p.get(name))
            .and_then(Value::as_i64)
            .map(|n| n.clamp(0, 1_000) as i32)
    };
    let class_a = m
        .lifecycle
        .as_ref()
        .is_some_and(|l| l.risk_class == RiskClass::A);
    let least_equal = if class_a {
        SHADOW_EQUAL_CLASS_A
    } else {
        SHADOW_EQUAL
    };
    // A task may ask for more care than the defaults, never for less (14 §5).
    Ok(StepRules {
        rungs,
        read_only,
        sequence_neutral: t
            .properties
            .as_ref()
            .and_then(|p| p.sequence_neutral)
            .unwrap_or(false),
        budget_ms: t.budget_ms.unwrap_or(BUDGET_MS).clamp(100, 60_000),
        shadow_required: asked("shadowRequired")
            .unwrap_or(SHADOW_EQUAL)
            .max(least_equal),
        param_sets: asked("minParameterSets")
            .filter(|_| !always_the_same)
            .unwrap_or(least_sets)
            .clamp(least_sets, 20),
        primary_runs: asked("primaryRunsRequired")
            .unwrap_or(PRIMARY_RUNS)
            .max(PRIMARY_RUNS),
        keepalive_every: asked("browserKeepAliveEvery")
            .unwrap_or(KEEPALIVE_EVERY)
            .clamp(2, KEEPALIVE_EVERY),
    })
}

/// What is kept of a general task: only the stages that allow some step more than the browser.
pub fn stored(m: &Manifest) -> Stored {
    let mut all = Stored::new();
    for (stage, s) in m.stages.iter() {
        let mut steps: BTreeMap<String, Option<StepRules>> = s
            .steps
            .keys()
            .map(|step| (step.clone(), rules(m, stage, step).ok()))
            .collect();
        if s.transport.is_some() {
            steps.insert(ANY_STEP.into(), rules(m, stage, ANY_STEP).ok());
        }
        if steps.values().any(Option::is_some) {
            all.insert(stage.clone(), steps);
        }
    }
    all
}

/// Where a run's rules come from.
pub enum Ladder<'a> {
    Courier(&'a Manifest),
    Task(Stored),
}

impl Ladder<'_> {
    pub fn rules(&self, stage: &str, step: &str) -> Result<StepRules, &'static str> {
        match self {
            Ladder::Courier(m) => rules(m, stage, step),
            Ladder::Task(stored) => stored
                .get(stage)
                .and_then(|steps| steps.get(step).or_else(|| steps.get(ANY_STEP)))
                .and_then(Option::clone)
                .ok_or("not_allowed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn manifest(change: impl Fn(&mut Value)) -> Manifest {
        let mut m: Value = serde_json::from_str(crate::task::courier::MANIFEST_JSON).unwrap();
        m["stages"]["lookup"]
            .as_object_mut()
            .unwrap()
            .remove("humanInput");
        m["stages"]["lookup"]["steps"]["search"]["transport"] = json!({
            "current": "browser", "allowed": ["browser", "hybrid:inpage", "hybrid:tap"],
            "properties": {"readOnly": true, "sequenceNeutral": true},
        });
        change(&mut m);
        crate::task::load::parse(&m.to_string()).unwrap()
    }

    #[test]
    fn a_task_may_ask_for_more_care_and_never_for_less() {
        let plain = rules(&manifest(|_| {}), "lookup", "search").unwrap();
        assert_eq!(
            plain.rungs,
            [TransportKind::HybridTap, TransportKind::HybridInpage]
        );
        assert_eq!(
            (
                plain.shadow_required,
                plain.param_sets,
                plain.primary_runs,
                plain.keepalive_every
            ),
            (10, 2, 10, 10)
        );
        let set = |p: Value| {
            let m = manifest(|m| {
                m["stages"]["lookup"]["steps"]["search"]["transport"]["promotion"] = p.clone();
            });
            rules(&m, "lookup", "search").unwrap()
        };
        let less = set(
            json!({"shadowRequired": 1, "minParameterSets": 0, "primaryRunsRequired": 1,
                              "browserKeepAliveEvery": 500}),
        );
        assert_eq!(less, plain);
        let more = set(
            json!({"shadowRequired": 20, "minParameterSets": 4, "primaryRunsRequired": 15,
                              "browserKeepAliveEvery": 5}),
        );
        assert_eq!(
            (
                more.shadow_required,
                more.param_sets,
                more.primary_runs,
                more.keepalive_every
            ),
            (20, 4, 15, 5)
        );
    }

    #[test]
    fn what_does_not_only_read_is_never_done_twice_to_compare() {
        for said in [
            json!({}),
            json!({"readOnly": false, "sequenceNeutral": true}),
        ] {
            let m = manifest(|m| {
                m["stages"]["lookup"]["steps"]["search"]["transport"]["properties"] = said.clone();
            });
            let rules = rules(&m, "lookup", "search").unwrap();
            assert_eq!(rules.rungs, [TransportKind::HybridTap]);
        }
    }

    #[test]
    fn a_request_without_inputs_needs_no_second_one() {
        let sets = |parameters: Value| {
            let m = manifest(|m| {
                for request in m["requestTypes"].as_object_mut().unwrap().values_mut() {
                    request["parameters"] = parameters.clone();
                }
            });
            rules(&m, "lookup", "search").unwrap().param_sets
        };
        assert_eq!(sets(json!({"type": "object", "properties": {}})), 1);
        assert_eq!(
            sets(json!({"type": "object", "properties": {"q": {"type": "string"}}})),
            2
        );
    }

    /// A stage that declares a transport itself never lends it to its irreversible step.
    #[test]
    fn what_is_kept_says_the_same_as_the_manifest() {
        let m = manifest(|m| {
            let lookup = &mut m["stages"]["lookup"];
            lookup["transport"] = lookup["steps"]["search"]["transport"].clone();
        });
        let kept = Ladder::Task(stored(&m));
        for step in ["search", "submit_answer", "anything"] {
            assert_eq!(
                kept.rules("lookup", step).ok(),
                rules(&m, "lookup", step).ok(),
                "{step}"
            );
        }
        assert!(kept.rules("lookup", "submit_answer").is_err());
        assert!(kept.rules("lookup", "anything").is_ok());
        assert!(kept.rules("queue", "main").is_err());
        let courier = crate::task::courier::load().unwrap();
        assert!(stored(courier).is_empty());
    }
}
