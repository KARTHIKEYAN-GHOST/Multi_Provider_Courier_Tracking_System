//! The `courier-tracking` task: its manifest, embedded at compile time, and the names its
//! code provides (09 §10). The "plugin" of this task is spread over the Engine and the
//! worker SDK; each name below says where it lives.

use std::sync::OnceLock;

use super::ConfigFault;
use super::load::load_str;
use super::manifest::Manifest;
use super::rules::{Context, PluginNames};

/// `tasks/courier-tracking/task.json`, as built into this binary.
pub const MANIFEST_JSON: &str = include_str!("../../../tasks/courier-tracking/task.json");

/// Stage handlers.
pub const HANDLERS: &[&str] = &[
    // Engine: services/dispatch.rs publishes the job to the courier's queue.
    "dispatch",
    // Worker SDK: the adapter's lookup, run by courier_adapter_sdk's runner.
    "lookup",
];

/// Artifact validators.
pub const VALIDATORS: &[&str] = &[
    // Engine: the job.result message is checked against contracts/schemas/v1 on receipt.
    "resultContract",
    // Worker SDK: errors.WrongShipment refuses an answer for another shipment.
    "shipmentMatches",
];

/// Adapters (delivery, cleanup, signatures, human-input channel).
pub const ADAPTERS: &[&str] = &[
    // Engine: services/events.rs stores the accepted result with the job's completion.
    "resultStore",
    // Worker SDK: sessions.py closes or keeps the courier session after the lookup.
    "workerSession",
    // Worker SDK: errors.py classifies the courier's answer.
    "adapterErrors",
    // Engine: the reaper and the challenge service classify what they end.
    "engineClassifier",
    // Engine: the API's challenge endpoints carry the person's answer.
    "engineApi",
];

/// Input parsers.
pub const PARSERS: &[&str] = &[
    // Engine: api/interventions.rs checks the answer's shape.
    "challengeAnswer",
];

pub fn plugin() -> PluginNames {
    PluginNames::from_lists(HANDLERS, &[], VALIDATORS, ADAPTERS, PARSERS, &[])
}

/// The context the Engine checks its manifest with: the full plugin, no v3 files (the task
/// declares no lifecycle, recording or transport blocks yet), and the agent not separated
/// (09 §11 F09 is not closed in this system).
pub fn context() -> Context {
    Context {
        plugin: Some(plugin()),
        ..Context::default()
    }
}

/// The embedded manifest, checked by every rule. The Engine calls this at start-up and
/// refuses to run on a `CONFIG_FAULT`.
pub fn load() -> Result<&'static Manifest, ConfigFault> {
    static LOADED: OnceLock<Result<Manifest, ConfigFault>> = OnceLock::new();
    LOADED
        .get_or_init(|| load_str(MANIFEST_JSON, &context()))
        .as_ref()
        .map_err(Clone::clone)
}

/// The run states a job row records in `run_state` (migration 0075). The rest pass within
/// one transaction (`validated_undelivered`, `delivering`) or are not used by this task
/// (holds, resuming, parked, closed, disabled).
pub fn recorded_states() -> std::collections::BTreeSet<super::graph::State> {
    use super::graph::State;
    [
        State::Created,
        State::Running("queue".into()),
        State::Running("lookup".into()),
        State::WaitingInput("lookup".into()),
        State::Complete,
        State::Cleared,
        State::AgentReviewRequired,
        State::EndedExternal("*".into()),
        // DAF Phase 5 (M10): the operator's hold before the result is shown.
        State::Held("before_delivery".into()),
        State::HeldAborted,
        State::HeldTimeout,
        // DAF Phase 9 (09 §13): the kill switch stopped the run while it ran.
        State::Disabled,
    ]
    .into_iter()
    .collect()
}

/// The rows of `daf_run_transitions` for this task: the generated table, as a job row can
/// see it (`graph::project`). A database test compares them with the migration's rows.
pub fn db_transitions() -> Result<Vec<(String, String, Option<String>)>, ConfigFault> {
    let m = load()?;
    let tables = super::graph::generate(m);
    let mut rows = Vec::new();
    for table in tables.values() {
        for ((from, to), guard) in super::graph::project(table, &recorded_states()) {
            let guard = guard.map(|g| {
                serde_json::to_value(g)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default()
            });
            rows.push((from.to_string(), to.to_string(), guard));
        }
    }
    rows.sort();
    rows.dedup();
    Ok(rows)
}

/// The rows of `daf_routes` for this task: each routed code and its disposition.
pub fn db_routes() -> Result<Vec<(String, String)>, ConfigFault> {
    let m = load()?;
    Ok(m.exceptions
        .routes
        .iter()
        .map(|(code, r)| {
            let disposition = serde_json::to_value(r.disposition)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default();
            (code.clone(), disposition)
        })
        .collect())
}

/// The codes whose failure report means the courier answered what was submitted: the
/// lookup stage's negative signatures (09 §2: "signatures that end the poll early with a
/// specific code"). After an answer was handed out, any other failure leaves the submission
/// without a completion: ambiguous (09 §3.4).
pub fn observed_failure_codes() -> Result<Vec<String>, ConfigFault> {
    let m = load()?;
    Ok(m.stages
        .get("lookup")
        .map(|s| {
            s.negative_signatures
                .iter()
                .map(|n| n.to_ascii_uppercase())
                .collect()
        })
        .unwrap_or_default())
}
