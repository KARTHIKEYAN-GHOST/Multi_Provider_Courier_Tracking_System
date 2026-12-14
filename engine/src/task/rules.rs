//! The validation rules beyond the JSON Schema (spec 09 §2 rules 1-7 and §23 rules 8-16).
//!
//! [`validate`] runs every rule and returns every fault, so one run of the checker shows
//! everything that is wrong with a manifest. Rule 0 collects the schema constraints that
//! the Rust types cannot express (patterns, bounds, constants) and a few sanity rules this
//! implementation adds; `docs/task-manifest.md` lists them.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::manifest::*;
use super::{ConfigFault, Fault};

/// The reserved successor that ends a request type's path (09 §2, stage `next`).
pub const COMPLETE: &str = "$complete";

/// The closed exception taxonomy (02 §6). `AMBIGUOUS_<STAGE>` is a family: it needs a route
/// per irreversible stage, or one `AMBIGUOUS_*` route for all of them.
pub const TAXONOMY: &[&str] = &[
    "HUMAN_CANCEL",
    "INPUT_TIMEOUT",
    "INPUT_STALE",
    "INPUT_REJECTED",
    "INPUT_ACK_UNCONFIRMED",
    "EXTERNAL_REJECTION",
    "EXTERNAL_ERROR",
    "SESSION_EXPIRED",
    "ENV_FAULT",
    "CONFIG_FAULT",
    "CONTROLLER_START_FAILED",
    "PROGRAM_DEFECT",
    "TRANSPORT_FALLBACK",
    "PROBE_STOP",
    "DELIVERY_UNCERTAIN",
    "CONTROLLER_EXITED",
    "HELD_ABORTED",
    "HELD_TIMEOUT",
    "UNKNOWN",
];

/// Codes the framework itself may raise beyond the taxonomy table (09 §8): known, so a
/// route for them resolves, but not required.
pub const FRAMEWORK_CODES: &[&str] = &["INPUT_CHALLENGE_UNAVAILABLE"];

/// The wildcard route key for every `AMBIGUOUS_<STAGE>` code.
pub const AMBIGUOUS_ANY: &str = "AMBIGUOUS_*";

/// Telemetry records every task must keep from day one (13 §4, 09 §23 rule 15).
pub const DAY_ONE_RECORDS: &[u32] = &[1, 2, 4, 5, 6, 7, 9, 11, 12, 13];

/// Input bindings 09 §4 names as the minimum for any human input.
pub const REQUIRED_BINDINGS: &[InputBinding] = &[
    InputBinding::SenderIsConversation,
    InputBinding::AllowListed,
    InputBinding::Run,
    InputBinding::CardReply,
    InputBinding::ProviderTimestamp,
    InputBinding::OneUse,
];

/// The most a hold may last with a live external session, and without one (rule 5).
pub const MAX_LIVE_HOLD_MS: u64 = 180_000;
pub const MAX_IDLE_HOLD_MS: u64 = 1_800_000;

/// The code for an intent without a completion at `stage` (09 §3.4).
pub fn ambiguous_code(stage: &str) -> String {
    format!("AMBIGUOUS_{}", stage.to_ascii_uppercase())
}

/// Names the task's code provides (09 §10), for rule 6. One flat set per kind: the
/// manifest's own names do not say which plugin table an adapter lives in.
#[derive(Debug, Clone, Default)]
pub struct PluginNames {
    /// Stage handlers and transport implementation handlers.
    pub handlers: BTreeSet<String>,
    /// Resume handlers named by stage checkpoints.
    pub resume: BTreeSet<String>,
    /// Artifact validators.
    pub validators: BTreeSet<String>,
    /// Delivery senders and reconcilers, cleanup, signature, inject and probe adapters,
    /// and the channels and readers of human inputs and chat triggers.
    pub adapters: BTreeSet<String>,
    /// Command grammars and input formats.
    pub parsers: BTreeSet<String>,
    /// Run-state migrations.
    pub migrations: BTreeSet<String>,
}

impl PluginNames {
    pub fn from_lists(
        handlers: &[&str],
        resume: &[&str],
        validators: &[&str],
        adapters: &[&str],
        parsers: &[&str],
        migrations: &[&str],
    ) -> Self {
        let set = |names: &[&str]| names.iter().map(|n| n.to_string()).collect();
        PluginNames {
            handlers: set(handlers),
            resume: set(resume),
            validators: set(validators),
            adapters: set(adapters),
            parsers: set(parsers),
            migrations: set(migrations),
        }
    }
}

/// What the rules need from outside the manifest. Files are read by `load.rs`; a value that
/// is `None` here was absent, and a rule that needs it fails closed.
#[derive(Debug, Clone, Default)]
pub struct Context {
    /// The task's code, for rule 6. `None` skips rule 6 (only for checking a manifest on its
    /// own; the Engine always passes its plugin).
    pub plugin: Option<PluginNames>,
    /// `charter.json` (12 §2), for rules 10 and 13.
    pub charter: Option<Value>,
    /// The broker's `lifecycle.json` (12 §1), for rule 16.
    pub lifecycle_state: Option<Value>,
    /// `path-inventory.json` (12 §4), for rule 14.
    pub path_inventory: Option<Value>,
    /// `index/transport.jsonl` lines (14 §7), for rule 12.
    pub transport_ledger: Vec<Value>,
    /// The agent runs as a separate OS user from the controller (09 §11, F09 closed).
    pub agent_privilege_separated: bool,
}

struct Checker<'a> {
    m: &'a Manifest,
    cx: &'a Context,
    faults: Vec<Fault>,
}

impl Checker<'_> {
    fn fault(&mut self, rule: u8, at: impl Into<String>, message: impl Into<String>) {
        self.faults.push(Fault {
            rule,
            at: at.into(),
            message: message.into(),
        });
    }
}

/// Runs every rule. `Ok` only when nothing is wrong.
pub fn validate(manifest: &Manifest, cx: &Context) -> Result<(), ConfigFault> {
    let mut c = Checker {
        m: manifest,
        cx,
        faults: Vec::new(),
    };
    rule0_schema(&mut c);
    rule1_names(&mut c);
    rule2_paths(&mut c);
    rule3_retry_scope(&mut c);
    rule4_delivery(&mut c);
    rule5_holds(&mut c);
    if let Some(plugin) = &cx.plugin {
        rule6_plugin(&mut c, plugin);
    }
    rule7_routes(&mut c);
    rule8_to_13_transport(&mut c);
    rule14_paths(&mut c);
    rule15_telemetry(&mut c);
    rule16_lifecycle(&mut c);
    if c.faults.is_empty() {
        Ok(())
    } else {
        let mut faults = c.faults;
        faults.sort();
        faults.dedup();
        Err(ConfigFault { faults })
    }
}

// ---- rule 0: schema constraints the types cannot hold, plus sanity rules -------------------

fn is_task_id(s: &str) -> bool {
    // ^[a-z][a-z0-9-]{2,40}$
    let b = s.as_bytes();
    (3..=41).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn is_semver(s: &str) -> bool {
    // ^[0-9]+\.[0-9]+\.[0-9]+$
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()))
}

fn is_command(s: &str) -> bool {
    // ^[a-z][a-z0-9_]{1,31}$
    let b = s.as_bytes();
    (2..=32).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
}

/// An exception code: upper-case letters, digits and underscores, starting with a letter.
pub fn is_code(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b[0].is_ascii_uppercase()
        && b.iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

/// The placeholders of an idempotency-key template (`{runId}:login` → `["runId"]`), or
/// `None` when the braces do not pair up or a placeholder is not a plain identifier.
pub fn template_fields(template: &str) -> Option<Vec<&str>> {
    let mut fields = Vec::new();
    let mut rest = template;
    loop {
        let open = rest.find('{');
        let close = rest.find('}');
        match (open, close) {
            (None, None) => return Some(fields),
            (Some(o), Some(c)) if o < c => {
                let name = &rest[o + 1..c];
                let ok = !name.is_empty()
                    && name.as_bytes()[0].is_ascii_alphabetic()
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
                if !ok || name.contains('{') {
                    return None;
                }
                fields.push(name);
                rest = &rest[c + 1..];
            }
            _ => return None,
        }
    }
}

fn in_list(value: &str, list: &[&str]) -> bool {
    list.contains(&value)
}

fn rule0_schema(c: &mut Checker) {
    let m = c.m;
    if m.schema_version != 1 {
        c.fault(0, "schemaVersion", "must be 1");
    }
    if !is_task_id(&m.id) {
        c.fault(0, "id", "must match ^[a-z][a-z0-9-]{2,40}$");
    }
    if !is_semver(&m.version) {
        c.fault(0, "version", "must be MAJOR.MINOR.PATCH");
    }
    if m.request_types.is_empty() {
        c.fault(0, "requestTypes", "needs at least one request type");
    }
    if m.triggers.is_empty() {
        c.fault(0, "triggers", "needs at least one trigger");
    }
    if m.stages.is_empty() {
        c.fault(0, "stages", "needs at least one stage");
    }
    for (name, rt) in m.request_types.iter() {
        if rt.path.is_empty() {
            c.fault(
                0,
                format!("requestTypes.{name}.path"),
                "needs at least one stage",
            );
        }
    }

    let mut commands = BTreeSet::new();
    for (i, t) in m.triggers.iter().enumerate() {
        if let Trigger::ChatCommand {
            command, aliases, ..
        } = t
        {
            if !is_command(command) {
                c.fault(
                    0,
                    format!("triggers[{i}].command"),
                    "must match ^[a-z][a-z0-9_]{1,31}$",
                );
            }
            for word in std::iter::once(command).chain(aliases) {
                if !commands.insert(word.clone()) {
                    c.fault(
                        0,
                        format!("triggers[{i}]"),
                        format!("command `{word}` is declared twice"),
                    );
                }
            }
        }
    }

    if let Some(grant) = &m.authorisation.start_grant {
        if grant.one_use == Some(false) {
            c.fault(0, "authorisation.startGrant.oneUse", "must be true");
        }
        if grant.ttl_ms.is_some_and(|t| t > 900_000) {
            c.fault(
                0,
                "authorisation.startGrant.ttlMs",
                "must be at most 900000",
            );
        }
    }

    let mut names = BTreeSet::new();
    for (i, r) in m.resources.iter().enumerate() {
        if r.max_concurrent == Some(0) {
            c.fault(
                0,
                format!("resources[{i}].maxConcurrent"),
                "must be at least 1",
            );
        }
        if !names.insert(&r.name) {
            c.fault(
                0,
                format!("resources[{i}]"),
                format!("resource `{}` is declared twice", r.name),
            );
        }
    }

    for (name, s) in m.stages.iter() {
        let at = format!("stages.{name}");
        if name == COMPLETE {
            c.fault(0, &at, "`$complete` is reserved and cannot name a stage");
        }
        if s.budget_ms == 0 {
            c.fault(0, format!("{at}.budgetMs"), "must be positive");
        }
        if s.max_submissions == Some(0) {
            c.fault(0, format!("{at}.maxSubmissions"), "must be at least 1");
        }
        if let Some(f) = &s.freshness
            && f.recheck_immediately_before == Some(false)
        {
            c.fault(
                0,
                format!("{at}.freshness.recheckImmediatelyBefore"),
                "must be true",
            );
        }
        if let Some(r) = &s.retry {
            if !(1..=5).contains(&r.max_attempts) {
                c.fault(0, format!("{at}.retry.maxAttempts"), "must be 1 to 5");
            }
            if r.only_before_first_irreversible == Some(false) {
                c.fault(
                    0,
                    format!("{at}.retry.onlyBeforeFirstIrreversible"),
                    "must be true",
                );
            }
            for code in &r.retry_on {
                if !is_code(code) {
                    c.fault(
                        0,
                        format!("{at}.retry.retryOn"),
                        format!("`{code}` is not an exception code"),
                    );
                }
            }
        }
        if s.positive_evidence.as_ref().is_some_and(|e| e.is_empty()) {
            c.fault(
                0,
                format!("{at}.positiveEvidence"),
                "needs at least one signature when present",
            );
        }
        // The schema's conditional: an irreversible stage names its idempotency key. This
        // implementation also asks it of a stage with an irreversible step, since the step's
        // key is derived from the stage's.
        if s.has_irreversible_action() {
            match &s.idempotency_key {
                None => c.fault(
                    0,
                    format!("{at}.idempotencyKey"),
                    "is required when the stage or one of its steps is irreversible",
                ),
                Some(key) => match template_fields(key) {
                    None => c.fault(
                        0,
                        format!("{at}.idempotencyKey"),
                        "has unbalanced braces or a bad placeholder",
                    ),
                    Some(fields) if !fields.contains(&"runId") => c.fault(
                        0,
                        format!("{at}.idempotencyKey"),
                        "must contain {runId}, so keys never collide across runs",
                    ),
                    Some(_) => {}
                },
            }
        } else if let Some(key) = &s.idempotency_key
            && template_fields(key).is_none()
        {
            c.fault(
                0,
                format!("{at}.idempotencyKey"),
                "has unbalanced braces or a bad placeholder",
            );
        }
        if let Some(t) = &s.transport {
            transport_schema(c, &format!("{at}.transport"), t);
        }
        for (step, st) in s.steps.iter() {
            if let Some(t) = &st.transport {
                transport_schema(c, &format!("{at}.steps.{step}.transport"), t);
            }
        }
    }

    for (name, h) in m.human_inputs.iter() {
        let at = format!("humanInputs.{name}");
        let unique: BTreeSet<_> = h.binding.iter().collect();
        if unique.len() != h.binding.len() {
            c.fault(0, format!("{at}.binding"), "lists a binding twice");
        }
        if h.binding.len() < 5 {
            c.fault(0, format!("{at}.binding"), "needs at least five bindings");
        }
        for b in REQUIRED_BINDINGS {
            if !h.binding.contains(b) {
                c.fault(
                    0,
                    format!("{at}.binding"),
                    format!(
                        "must include {}",
                        serde_json::to_string(b).unwrap_or_default()
                    ),
                );
            }
        }
        if h.not_before_card_ready == Some(false) {
            c.fault(0, format!("{at}.notBeforeCardReady"), "must be true");
        }
        if let Some(s) = &h.suggestions
            && s.max_ranked.is_some_and(|n| n > 3)
        {
            c.fault(
                0,
                format!("{at}.suggestions.maxRanked"),
                "must be at most 3",
            );
        }
        if h.max_age_ms == 0 {
            c.fault(0, format!("{at}.maxAgeMs"), "must be positive");
        }
    }

    for (name, a) in m.artifacts.iter() {
        if a.validators.is_empty() {
            c.fault(
                0,
                format!("artifacts.{name}.validators"),
                "needs at least one validator",
            );
        }
    }

    let mut keys = BTreeSet::new();
    for (i, d) in m.delivery.iter().enumerate() {
        if !keys.insert(&d.key) {
            c.fault(
                0,
                format!("delivery[{i}].key"),
                format!("outbox key `{}` is used twice", d.key),
            );
        }
    }
    let mut cleanups = BTreeSet::new();
    for (i, cl) in m.cleanup.iter().enumerate() {
        if !cleanups.insert(&cl.name) {
            c.fault(
                0,
                format!("cleanup[{i}].name"),
                format!("cleanup `{}` is declared twice", cl.name),
            );
        }
        if cl.evidence.is_empty() {
            c.fault(
                0,
                format!("cleanup[{i}].evidence"),
                "needs at least one kind of evidence",
            );
        }
    }

    for code in m.exceptions.routes.keys() {
        if code != AMBIGUOUS_ANY && !is_code(code) {
            c.fault(
                0,
                format!("exceptions.routes.{code}"),
                "is not an exception code",
            );
        }
    }
    for (i, s) in m.exceptions.signatures.iter().enumerate() {
        if !is_code(&s.code) {
            c.fault(
                0,
                format!("exceptions.signatures[{i}].code"),
                "is not an exception code",
            );
        }
    }

    for (name, h) in m.hold_points.iter() {
        if h.default_hold_ms.is_some_and(|d| d > h.max_hold_ms) {
            c.fault(
                0,
                format!("holdPoints.{name}.defaultHoldMs"),
                "is longer than maxHoldMs",
            );
        }
    }
    for (name, p) in m.inject_points.iter() {
        if p.semantics.as_deref().is_some_and(|s| s != "at_most_once") {
            c.fault(
                0,
                format!("injectPoints.{name}.semantics"),
                "must be at_most_once",
            );
        }
    }

    if let Some(t) = &m.telemetry {
        if t.envelope_version != 1 {
            c.fault(0, "telemetry.envelopeVersion", "must be 1");
        }
        if t.usage_source != "host_accounting" {
            c.fault(0, "telemetry.usageSource", "must be host_accounting");
        }
    }
    if let Some(p) = &m.transport_policy {
        if p.max_probes_per_run != 1 {
            c.fault(0, "transportPolicy.maxProbesPerRun", "must be 1");
        }
        if p.max_probes_per_day == Some(0) {
            c.fault(0, "transportPolicy.maxProbesPerDay", "must be at least 1");
        }
        if !in_list(
            &p.probing,
            &["disabled_until_owner_enables", "enabled_by_owner"],
        ) {
            c.fault(0, "transportPolicy.probing", "is not a known value");
        }
        if p.probe_window
            .as_deref()
            .is_some_and(|w| w != "after_artifacts_validated_before_logout")
        {
            c.fault(
                0,
                "transportPolicy.probeWindow",
                "must be after_artifacts_validated_before_logout",
            );
        }
        for ctx in &p.not_during {
            if !in_list(
                ctx,
                &[
                    "recovery",
                    "hold",
                    "retry",
                    "recording",
                    "supervised",
                    "exception",
                    "slow_run",
                ],
            ) {
                c.fault(
                    0,
                    "transportPolicy.notDuring",
                    format!("`{ctx}` is not a known context"),
                );
            }
        }
    }
}

fn transport_schema(c: &mut Checker, at: &str, t: &Transport) {
    const STATUS: &[&str] = &[
        "candidate",
        "shadow",
        "primary_with_fallback",
        "promoted",
        "production",
        "demoted",
        "rejected",
    ];
    const STATE: &[&str] = &[
        "browser_only",
        "candidate",
        "approved_shadow",
        "shadowing",
        "promotable",
        "primary_with_fallback",
        "promoted",
        "demoted",
        "rejected",
        "banned",
    ];
    const MODE: &[&str] = &[
        "tap_compare",
        "shadow_after_artifacts_validated",
        "primary_with_fallback",
    ];
    for (kind, imp) in t.implementations.iter() {
        if serde_json::from_value::<TransportKind>(Value::String(kind.clone())).is_err() {
            c.fault(
                0,
                format!("{at}.implementations.{kind}"),
                "is not a transport",
            );
        }
        if !in_list(&imp.status, STATUS) {
            c.fault(
                0,
                format!("{at}.implementations.{kind}.status"),
                "is not a known status",
            );
        }
        if imp
            .role
            .as_deref()
            .is_some_and(|r| !in_list(r, &["primary", "validator"]))
        {
            c.fault(
                0,
                format!("{at}.implementations.{kind}.role"),
                "is not a known role",
            );
        }
    }
    if t.state.as_deref().is_some_and(|s| !in_list(s, STATE)) {
        c.fault(0, format!("{at}.state"), "is not a known state");
    }
    if let Some(p) = &t.probe
        && p.mode.as_deref().is_some_and(|m| !in_list(m, MODE))
    {
        c.fault(0, format!("{at}.probe.mode"), "is not a known mode");
    }
    if t.max_attempts_per_run.is_some_and(|n| n != 1) {
        c.fault(0, format!("{at}.maxAttemptsPerRun"), "must be 1");
    }
    if let Some(f) = &t.fallback {
        if f.to.as_deref().is_some_and(|to| to != "browser") {
            c.fault(0, format!("{at}.fallback.to"), "must be browser");
        }
        if f.otherwise
            .as_deref()
            .is_some_and(|o| o != "agent_review_required")
        {
            c.fault(
                0,
                format!("{at}.fallback.otherwise"),
                "must be agent_review_required",
            );
        }
    }
}

// ---- rule 1: every name resolves -----------------------------------------------------------

/// The request types a stage, artifact or delivery entry applies to: its own list, or every
/// request type when it has none.
fn applies_to<'a>(m: &'a Manifest, own: &'a Option<Vec<String>>) -> Vec<&'a str> {
    match own {
        Some(list) => list.iter().map(String::as_str).collect(),
        None => m.request_types.keys().map(String::as_str).collect(),
    }
}

fn rule1_names(c: &mut Checker) {
    let m = c.m;
    let is_stage = |n: &str| m.stages.contains_key(n);
    let is_rt = |n: &str| m.request_types.contains_key(n);

    for (name, s) in m.stages.iter() {
        let at = format!("stages.{name}");
        for n in &s.next {
            if n != COMPLETE && !is_stage(n) {
                c.fault(1, format!("{at}.next"), format!("`{n}` is not a stage"));
            }
        }
        if let Some(h) = &s.hold_point
            && !m.hold_points.contains_key(h)
        {
            c.fault(
                1,
                format!("{at}.holdPoint"),
                format!("`{h}` is not a hold point"),
            );
        }
        if let Some(p) = &s.inject_point
            && !m.inject_points.contains_key(p)
        {
            c.fault(
                1,
                format!("{at}.injectPoint"),
                format!("`{p}` is not an inject point"),
            );
        }
        if let Some(h) = &s.human_input
            && !m.human_inputs.contains_key(h)
        {
            c.fault(
                1,
                format!("{at}.humanInput"),
                format!("`{h}` is not a human input"),
            );
        }
        for rt in s.request_types.iter().flatten() {
            if !is_rt(rt) {
                c.fault(
                    1,
                    format!("{at}.requestTypes"),
                    format!("`{rt}` is not a request type"),
                );
            }
        }
    }
    for (name, rt) in m.request_types.iter() {
        for s in &rt.path {
            if !is_stage(s) {
                c.fault(
                    1,
                    format!("requestTypes.{name}.path"),
                    format!("`{s}` is not a stage"),
                );
            }
        }
    }
    for (i, t) in m.triggers.iter().enumerate() {
        if let Trigger::Schedule { request_type, .. } = t
            && !is_rt(request_type)
        {
            c.fault(
                1,
                format!("triggers[{i}].requestType"),
                format!("`{request_type}` is not a request type"),
            );
        }
    }
    for (name, a) in m.artifacts.iter() {
        let at = format!("artifacts.{name}");
        if !is_stage(&a.produced_by) {
            c.fault(
                1,
                format!("{at}.producedBy"),
                format!("`{}` is not a stage", a.produced_by),
            );
            continue;
        }
        for rt in a.request_types.iter().flatten() {
            if !is_rt(rt) {
                c.fault(
                    1,
                    format!("{at}.requestTypes"),
                    format!("`{rt}` is not a request type"),
                );
            }
        }
        // The producing stage is on the path of every request type the artifact is for.
        let rts = applies_to(m, &a.request_types);
        let on_some_path = rts.iter().any(|rt| {
            m.request_types
                .get(*rt)
                .is_some_and(|r| r.path.contains(&a.produced_by))
        });
        if a.request_types.is_some() {
            for rt in rts {
                if let Some(r) = m.request_types.get(rt)
                    && !r.path.contains(&a.produced_by)
                {
                    c.fault(
                        1,
                        format!("{at}.producedBy"),
                        format!(
                            "`{}` is not on the path of request type `{rt}`",
                            a.produced_by
                        ),
                    );
                }
            }
        } else if !on_some_path {
            c.fault(
                1,
                format!("{at}.producedBy"),
                format!("`{}` is on no request type's path", a.produced_by),
            );
        }
    }
    for (i, d) in m.delivery.iter().enumerate() {
        let at = format!("delivery[{i}]");
        for rt in d.request_types.iter().flatten() {
            if !is_rt(rt) {
                c.fault(
                    1,
                    format!("{at}.requestTypes"),
                    format!("`{rt}` is not a request type"),
                );
            }
        }
        for a in &d.artifacts {
            match m.artifacts.get(a) {
                None => c.fault(
                    1,
                    format!("{at}.artifacts"),
                    format!("`{a}` is not an artifact"),
                ),
                Some(art) => {
                    // Every request type the entry delivers for produces the artifact.
                    for rt in applies_to(m, &d.request_types) {
                        let for_rt = art
                            .request_types
                            .as_ref()
                            .is_none_or(|l| l.iter().any(|x| x == rt));
                        let on_path = m
                            .request_types
                            .get(rt)
                            .is_some_and(|r| r.path.contains(&art.produced_by));
                        if !(for_rt && on_path) {
                            c.fault(
                                1,
                                format!("{at}.artifacts"),
                                format!("`{a}` is not produced for request type `{rt}`"),
                            );
                        }
                    }
                }
            }
        }
    }
    for (i, s) in m.exceptions.signatures.iter().enumerate() {
        for st in &s.stages {
            if !is_stage(st) {
                c.fault(
                    1,
                    format!("exceptions.signatures[{i}].stages"),
                    format!("`{st}` is not a stage"),
                );
            }
        }
    }
    if let Some(r) = &m.recording {
        for st in &r.plan_burst_for {
            if !is_stage(st) {
                c.fault(
                    1,
                    "recording.planBurstFor",
                    format!("`{st}` is not a stage"),
                );
            }
        }
    }
    // Route keys resolve: rule 7 needs the set of known codes, so the check is there.
}

// ---- rule 2: every path is a walk of the graph ending in $complete --------------------------

fn rule2_paths(c: &mut Checker) {
    let m = c.m;
    for (name, rt) in m.request_types.iter() {
        let at = format!("requestTypes.{name}.path");
        let mut seen = BTreeSet::new();
        for (i, s) in rt.path.iter().enumerate() {
            if !seen.insert(s) {
                c.fault(
                    2,
                    &at,
                    format!("visits `{s}` twice; a path visits each stage at most once"),
                );
            }
            let Some(stage) = m.stages.get(s) else {
                continue;
            };
            if let Some(only) = &stage.request_types
                && !only.contains(name)
            {
                c.fault(
                    2,
                    &at,
                    format!("`{s}` is not declared for request type `{name}`"),
                );
            }
            match rt.path.get(i + 1) {
                Some(next) if !stage.next.contains(next) => {
                    c.fault(
                        2,
                        &at,
                        format!("`{next}` does not follow `{s}`: it is not in its next"),
                    );
                }
                None if !stage.next.iter().any(|n| n == COMPLETE) => {
                    c.fault(
                        2,
                        &at,
                        format!("ends at `{s}`, whose next does not include $complete"),
                    );
                }
                _ => {}
            }
        }
    }
}

// ---- rule 3: retries only before the first irreversible action -----------------------------

fn rule3_retry_scope(c: &mut Checker) {
    let m = c.m;
    for (name, rt) in m.request_types.iter() {
        // The first stage that acts irreversibly or consumes a person's input (09 §3.5).
        let first = rt.path.iter().position(|s| {
            m.stages
                .get(s)
                .is_some_and(|st| st.has_irreversible_action() || st.human_input.is_some())
        });
        for (i, s) in rt.path.iter().enumerate() {
            let Some(stage) = m.stages.get(s) else {
                continue;
            };
            let Some(retry) = &stage.retry else { continue };
            if retry.max_attempts <= 1 {
                continue;
            }
            if stage.irreversible {
                c.fault(
                    3,
                    format!("stages.{s}.retry"),
                    "an irreversible stage cannot be retried",
                );
            } else if first.is_some_and(|f| i >= f) {
                let f = &rt.path[first.unwrap_or_default()];
                c.fault(3, format!("stages.{s}.retry"), format!("is or follows `{f}` on request type `{name}`, which acts irreversibly or takes a person's input; retries are allowed only before"));
            }
        }
    }
}

// ---- rule 4: deliveries need receipts, delivered artifacts need validators ------------------

fn rule4_delivery(c: &mut Checker) {
    let m = c.m;
    for (i, d) in m.delivery.iter().enumerate() {
        let at = format!("delivery[{i}].receipt");
        match &d.receipt {
            None => c.fault(4, &at, "is missing; every delivery needs a receipt"),
            Some(r) => {
                if r.required != Some(true) {
                    c.fault(4, format!("{at}.required"), "must be true");
                }
                if r.proof_fields.is_empty() {
                    c.fault(
                        4,
                        format!("{at}.proofFields"),
                        "needs at least one proof field",
                    );
                }
                if r.budget_ms.is_none() {
                    c.fault(4, format!("{at}.budgetMs"), "is required");
                }
            }
        }
        for a in &d.artifacts {
            if m.artifacts
                .get(a)
                .is_some_and(|art| art.validators.is_empty())
            {
                c.fault(
                    4,
                    format!("delivery[{i}].artifacts"),
                    format!("`{a}` has no validator"),
                );
            }
        }
    }
}

// ---- rule 5: hold limits -------------------------------------------------------------------

fn rule5_holds(c: &mut Checker) {
    let m = c.m;
    for (name, h) in m.hold_points.iter() {
        let at = format!("holdPoints.{name}");
        if h.session_active {
            if h.probe.is_none() {
                c.fault(
                    5,
                    format!("{at}.probe"),
                    "is required while the external session is live",
                );
            }
            if h.max_hold_ms > MAX_LIVE_HOLD_MS {
                c.fault(
                    5,
                    format!("{at}.maxHoldMs"),
                    format!("must be at most {MAX_LIVE_HOLD_MS} with a live session"),
                );
            }
        } else if h.max_hold_ms > MAX_IDLE_HOLD_MS {
            c.fault(
                5,
                format!("{at}.maxHoldMs"),
                format!("must be at most {MAX_IDLE_HOLD_MS}"),
            );
        }
    }
}

// ---- rule 6: every name of code exists in the plugin ---------------------------------------

fn rule6_plugin(c: &mut Checker, p: &PluginNames) {
    let m = c.m;
    let mut need: Vec<(String, &BTreeSet<String>, String, &'static str)> = Vec::new();
    let mut add = |at: String, set, name: &str, kind| need.push((at, set, name.to_string(), kind));
    for (name, s) in m.stages.iter() {
        add(
            format!("stages.{name}.handler"),
            &p.handlers,
            &s.handler,
            "handler",
        );
        if let Some(r) = s
            .checkpoint
            .as_ref()
            .and_then(|c| c.resume_handler.as_ref())
        {
            add(
                format!("stages.{name}.checkpoint.resumeHandler"),
                &p.resume,
                r,
                "resume handler",
            );
        }
        let transports = s
            .transport
            .iter()
            .map(|t| (format!("stages.{name}.transport"), t))
            .chain(s.steps.iter().filter_map(|(step, st)| {
                st.transport
                    .as_ref()
                    .map(|t| (format!("stages.{name}.steps.{step}.transport"), t))
            }));
        for (at, t) in transports {
            for (kind, imp) in t.implementations.iter() {
                add(
                    format!("{at}.implementations.{kind}.handler"),
                    &p.handlers,
                    &imp.handler,
                    "handler",
                );
            }
        }
    }
    for (name, a) in m.artifacts.iter() {
        for v in &a.validators {
            add(
                format!("artifacts.{name}.validators"),
                &p.validators,
                v,
                "validator",
            );
        }
    }
    for (i, d) in m.delivery.iter().enumerate() {
        if let Some(a) = &d.adapter {
            add(format!("delivery[{i}].adapter"), &p.adapters, a, "adapter");
        }
        if let Some(r) = d.receipt.as_ref().and_then(|r| r.reconcile.as_ref()) {
            add(
                format!("delivery[{i}].receipt.reconcile"),
                &p.adapters,
                r,
                "adapter",
            );
        }
    }
    for (i, cl) in m.cleanup.iter().enumerate() {
        add(
            format!("cleanup[{i}].adapter"),
            &p.adapters,
            &cl.adapter,
            "adapter",
        );
    }
    for (i, s) in m.exceptions.signatures.iter().enumerate() {
        add(
            format!("exceptions.signatures[{i}].adapter"),
            &p.adapters,
            &s.adapter,
            "adapter",
        );
    }
    for (name, ip) in m.inject_points.iter() {
        add(
            format!("injectPoints.{name}.adapter"),
            &p.adapters,
            &ip.adapter,
            "adapter",
        );
    }
    for (name, h) in m.hold_points.iter() {
        if let Some(probe) = &h.probe {
            add(
                format!("holdPoints.{name}.probe"),
                &p.adapters,
                probe,
                "adapter",
            );
        }
    }
    for (name, h) in m.human_inputs.iter() {
        add(
            format!("humanInputs.{name}.channel"),
            &p.adapters,
            &h.channel,
            "adapter",
        );
        add(
            format!("humanInputs.{name}.format"),
            &p.parsers,
            &h.format,
            "parser",
        );
        if let Some(r) = h.suggestions.as_ref().and_then(|s| s.reader.as_ref()) {
            add(
                format!("humanInputs.{name}.suggestions.reader"),
                &p.adapters,
                r,
                "adapter",
            );
        }
    }
    for (i, t) in m.triggers.iter().enumerate() {
        if let Trigger::ChatCommand {
            channel, grammar, ..
        } = t
        {
            add(
                format!("triggers[{i}].grammar"),
                &p.parsers,
                grammar,
                "parser",
            );
            if let Some(ch) = channel {
                add(format!("triggers[{i}].channel"), &p.adapters, ch, "adapter");
            }
        }
    }
    for (i, mig) in m.migrations.iter().enumerate() {
        add(format!("migrations[{i}]"), &p.migrations, mig, "migration");
    }
    for (at, set, name, kind) in need {
        if !set.contains(&name) {
            c.fault(6, at, format!("the plugin has no {kind} `{name}`"));
        }
    }
}

// ---- rule 7: every code has a route, every route is a known code ---------------------------

/// Every stage that needs an `AMBIGUOUS_<STAGE>` route: it acts irreversibly.
pub fn irreversible_stages(m: &Manifest) -> Vec<&str> {
    m.stages
        .iter()
        .filter(|(_, s)| s.has_irreversible_action())
        .map(|(n, _)| n.as_str())
        .collect()
}

/// Task-specific codes the manifest can raise: signature codes and retry codes. Each needs
/// a route (09 §2: "every code in 02 §6 plus task-specific codes MUST have a route").
pub fn task_codes(m: &Manifest) -> BTreeSet<String> {
    let mut codes: BTreeSet<String> = m
        .exceptions
        .signatures
        .iter()
        .map(|s| s.code.clone())
        .collect();
    for s in m.stages.values() {
        if let Some(r) = &s.retry {
            codes.extend(r.retry_on.iter().cloned());
        }
    }
    codes
}

fn rule7_routes(c: &mut Checker) {
    let m = c.m;
    let routes = &m.exceptions.routes;
    let irreversible = irreversible_stages(m);

    let mut required: BTreeSet<String> = TAXONOMY.iter().map(|s| s.to_string()).collect();
    required.extend(task_codes(m));
    for code in &required {
        if !routes.contains_key(code) {
            c.fault(7, "exceptions.routes", format!("`{code}` has no route"));
        }
    }
    if !routes.contains_key(AMBIGUOUS_ANY) {
        for s in &irreversible {
            let code = ambiguous_code(s);
            if !routes.contains_key(&code) {
                c.fault(
                    7,
                    "exceptions.routes",
                    format!("`{code}` has no route (or add `{AMBIGUOUS_ANY}`)"),
                );
            }
        }
    }

    // Rule 1 for route keys: a route is for a code something can raise.
    let mut known = required;
    known.extend(FRAMEWORK_CODES.iter().map(|s| s.to_string()));
    known.extend(irreversible.iter().map(|s| ambiguous_code(s)));
    for s in m.stages.values() {
        known.extend(s.negative_signatures.iter().map(|n| n.to_ascii_uppercase()));
    }
    for code in routes.keys() {
        if code == AMBIGUOUS_ANY {
            if irreversible.is_empty() {
                c.fault(
                    1,
                    "exceptions.routes",
                    format!("`{AMBIGUOUS_ANY}` is declared but no stage acts irreversibly"),
                );
            }
        } else if !known.contains(code) {
            c.fault(1, format!("exceptions.routes.{code}"), "is not a code of the taxonomy, a signature, a retry policy or a negative signature");
        }
    }
    // DAF Phase 3 (M7): a route's class is one of the closed taxonomy (02 §6). A code of the
    // taxonomy (or of the AMBIGUOUS_<STAGE> family) is its own class. Any other code may name
    // one; without it the code counts as UNKNOWN (`taxonomy::classify`). The spec's own
    // manifests name none, so a missing class is not a fault; the courier task names one for
    // every code the Engine can record (a test in `taxonomy` checks it).
    for (code, r) in routes.iter() {
        let own = TAXONOMY.contains(&code.as_str()) || code.starts_with("AMBIGUOUS_");
        let at = format!("exceptions.routes.{code}.class");
        match (&r.class, own) {
            (None, true) => {}
            (Some(class), true) if class == code => {}
            (Some(_), true) => c.fault(7, at, "a code of the taxonomy is its own class"),
            (None, false) => {}
            (Some(class), false)
                if TAXONOMY.contains(&class.as_str())
                    || (class.starts_with("AMBIGUOUS_") && class != AMBIGUOUS_ANY) => {}
            (Some(class), false) => {
                c.fault(7, at, format!("`{class}` is not a class of the taxonomy"))
            }
        }
        if let Some(reason) = &r.reason {
            let well_formed = !reason.is_empty()
                && reason.len() <= 48
                && reason
                    .chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch == '_' || ch == '{' || ch == '}')
                && reason
                    .replace("{kind}", "")
                    .chars()
                    .all(|ch| ch != '{' && ch != '}');
            if !well_formed {
                c.fault(
                    7,
                    format!("exceptions.routes.{code}.reason"),
                    "must be lowercase words joined by _ (with {kind} at most)",
                );
            }
        }
    }
    // Sanity (rule 0): an agent route grants the agent at least one action (09 §11).
    for (code, r) in routes.iter() {
        if r.disposition == Disposition::Agent && r.allowed_agent_actions.is_empty() {
            c.fault(
                0,
                format!("exceptions.routes.{code}.allowedAgentActions"),
                "an agent route needs at least one allowed action",
            );
        }
    }
}

// ---- rules 8-13: transport -----------------------------------------------------------------

fn charter_flag(cx: &Context, key: &str) -> Option<bool> {
    cx.charter
        .as_ref()
        .and_then(|c| c.get(key))
        .and_then(Value::as_bool)
}

fn terms_confirmed(cx: &Context) -> bool {
    cx.charter
        .as_ref()
        .and_then(|c| c.get("termsConfirmed"))
        .is_some_and(|t| t.is_object() && !t.as_object().is_some_and(|o| o.is_empty()))
}

/// The last promotion decision in the ledger for this stage, step and transport.
fn ledger_promoted(
    cx: &Context,
    stage: &str,
    step: Option<&str>,
    transport: TransportKind,
) -> bool {
    let mut promoted = false;
    for line in &cx.transport_ledger {
        let same = line.get("type").and_then(Value::as_str) == Some("transport.attempt")
            && line.get("stage").and_then(Value::as_str) == Some(stage)
            && line.get("step").and_then(Value::as_str) == step
            && line.get("transport").and_then(Value::as_str) == Some(transport.as_str());
        if !same {
            continue;
        }
        match line.get("decision").and_then(Value::as_str) {
            Some("promoted") => promoted = true,
            Some("demoted") | Some("rejected") => promoted = false,
            _ => {}
        }
    }
    promoted
}

fn rule8_to_13_transport(c: &mut Checker) {
    let m = c.m;
    let never_probe: BTreeSet<&str> = m
        .transport_policy
        .iter()
        .flat_map(|p| p.never_probe.iter().map(String::as_str))
        .collect();
    let mut list: Vec<(String, &str, Option<&str>, &Transport, bool)> = Vec::new();
    for (name, s) in m.stages.iter() {
        let browser_only = s.human_input.is_some() || never_probe.contains(name.as_str());
        if let Some(t) = &s.transport {
            list.push((
                format!("stages.{name}.transport"),
                name,
                None,
                t,
                browser_only,
            ));
        }
        for (step, st) in s.steps.iter() {
            if let Some(t) = &st.transport {
                list.push((
                    format!("stages.{name}.steps.{step}.transport"),
                    name,
                    Some(step),
                    t,
                    browser_only,
                ));
            }
        }
    }
    for (at, stage, step, t, browser_only) in list {
        // Rule 8.
        if browser_only && (t.allowed != [TransportKind::Browser] || t.never_direct != Some(true)) {
            c.fault(8, &at, "a stage with a human input, or listed in neverProbe, must allow only browser and set neverDirect");
        }
        // Rule 9.
        if !t.allowed.contains(&TransportKind::Browser) {
            c.fault(9, format!("{at}.allowed"), "must contain browser");
        }
        let unique: BTreeSet<_> = t.allowed.iter().collect();
        if unique.len() != t.allowed.len() {
            c.fault(9, format!("{at}.allowed"), "lists a transport twice");
        }
        if !t.allowed.contains(&t.current) {
            c.fault(9, format!("{at}.current"), "is not in allowed");
        }
        if let Some(max) = t.max_transport
            && (t.current > max || t.allowed.iter().any(|a| *a > max))
        {
            c.fault(9, &at, format!("goes past maxTransport {}", max.as_str()));
        }
        if t.never_direct == Some(true) && t.allowed.contains(&TransportKind::Direct) {
            c.fault(
                9,
                format!("{at}.allowed"),
                "allows direct although neverDirect is set",
            );
        }
        // Rule 10.
        if t.allowed.contains(&TransportKind::Direct) {
            let policy = m
                .transport_policy
                .as_ref()
                .is_some_and(|p| p.allow_direct_transport);
            if !policy || charter_flag(c.cx, "allowDirectTransport") != Some(true) {
                c.fault(10, format!("{at}.allowed"), "direct needs transportPolicy.allowDirectTransport and the charter's allowDirectTransport");
            }
        }
        // Rule 11.
        if let Some(f) = &t.fallback
            && f.allowed_when
                .contains(&FallbackWhen::ReadOnlyAndSequenceNeutral)
        {
            let props = t.properties.as_ref();
            let ok = props
                .is_some_and(|p| p.read_only == Some(true) && p.sequence_neutral == Some(true));
            if !ok {
                c.fault(11, format!("{at}.fallback.allowedWhen"), "read_only_and_sequence_neutral needs properties.readOnly and properties.sequenceNeutral");
            }
        }
        // Rule 12.
        if t.current != TransportKind::Browser && !ledger_promoted(c.cx, stage, step, t.current) {
            c.fault(
                12,
                format!("{at}.current"),
                format!(
                    "the transport ledger shows no promotion to {}",
                    t.current.as_str()
                ),
            );
        }
        // Rule 13.
        let level = t.probe.as_ref().and_then(|p| p.level);
        let probe_l2 = level.is_some_and(|l| l >= ProbeLevel::L2);
        if (t.current != TransportKind::Browser || probe_l2) && !terms_confirmed(c.cx) {
            c.fault(
                13,
                &at,
                "a non-browser transport or an L2+ probe needs charter.termsConfirmed",
            );
        }
        if let Some(level) = level
            && !c.cx.agent_privilege_separated
        {
            let above = m
                .transport_policy
                .as_ref()
                .and_then(|p| p.requires_privilege_separation_above)
                .unwrap_or(ProbeLevel::L1);
            if level > above {
                c.fault(
                    13,
                    format!("{at}.probe.level"),
                    format!(
                        "probes above {above:?} need the agent's privileges separated (09 §11)"
                    ),
                );
            }
        }
    }
}

// ---- rule 14: path inventory ---------------------------------------------------------------

fn rule14_paths(c: &mut Checker) {
    let m = c.m;
    let used: BTreeMap<&str, Vec<&str>> = m
        .stages
        .iter()
        .flat_map(|(s, st)| st.path_ids.iter().map(move |p| (p.as_str(), s.as_str())))
        .fold(BTreeMap::new(), |mut acc, (p, s)| {
            acc.entry(p).or_insert_with(Vec::new).push(s);
            acc
        });
    if used.is_empty() && m.lifecycle.is_none() {
        return;
    }
    let Some(inv) = &c.cx.path_inventory else {
        c.fault(
            14,
            "lifecycle.pathInventoryRef",
            "the path inventory is missing or unreadable",
        );
        return;
    };
    let paths: Vec<&Value> = inv
        .get("paths")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    if inv.get("paths").and_then(Value::as_array).is_none() {
        c.fault(14, "pathInventory.paths", "is missing");
    }
    let ids: BTreeSet<&str> = paths
        .iter()
        .filter_map(|p| p.get("pathId").and_then(Value::as_str))
        .collect();
    for (p, stages) in &used {
        if !ids.contains(p) {
            c.fault(
                14,
                format!("stages.{}.pathIds", stages[0]),
                format!("`{p}` is not in the path inventory"),
            );
        }
    }
    for p in &paths {
        let status = p.get("status").and_then(Value::as_str);
        if matches!(status, Some("scripted") | Some("live_proven")) {
            let id = p.get("pathId").and_then(Value::as_str).unwrap_or("?");
            if !used.contains_key(id) {
                c.fault(
                    14,
                    "pathInventory.paths",
                    format!("scripted path `{id}` is served by no stage"),
                );
            }
        }
    }
}

// ---- rule 15: telemetry and recording ------------------------------------------------------

fn rule15_telemetry(c: &mut Checker) {
    let m = c.m;
    if let Some(t) = &m.telemetry
        && let TelemetryRecords::List(list) = &t.records
    {
        for r in list {
            if !(1..=22).contains(r) {
                c.fault(
                    15,
                    "telemetry.records",
                    format!("{r} is not a record number (1-22)"),
                );
            }
        }
        for core in DAY_ONE_RECORDS {
            if !list.contains(core) {
                c.fault(
                    15,
                    "telemetry.records",
                    format!("must include day-one record {core}"),
                );
            }
        }
    }
    if let Some(r) = &m.recording {
        if r.value_refs_only != Some(true) {
            c.fault(15, "recording.valueRefsOnly", "must be true");
        }
        if r.sanitiser.fail_closed != Some(true) {
            c.fault(15, "recording.sanitiser.failClosed", "must be true");
        }
    }
}

// ---- rule 16: lifecycle matches the broker's copy ------------------------------------------

fn rule16_lifecycle(c: &mut Checker) {
    let m = c.m;
    let Some(l) = &m.lifecycle else { return };
    let Some(state) = &c.cx.lifecycle_state else {
        c.fault(
            16,
            "lifecycle.stateRef",
            "the broker's lifecycle.json is missing or unreadable",
        );
        return;
    };
    let phase = state.get("state").and_then(Value::as_str);
    if phase != Some(l.phase.as_str()) {
        c.fault(
            16,
            "lifecycle.phase",
            format!(
                "is {} but the broker's lifecycle.json says {}",
                l.phase.as_str(),
                phase.unwrap_or("nothing")
            ),
        );
    }
    if state.get("taskId").and_then(Value::as_str) != Some(m.id.as_str()) {
        c.fault(
            16,
            "lifecycle.stateRef",
            "lifecycle.json is for another task",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        assert!(is_task_id("courier-tracking"));
        assert!(!is_task_id("ab"));
        assert!(!is_task_id("Courier"));
        assert!(!is_task_id(&format!("a{}", "b".repeat(41))));
        assert!(is_task_id(&format!("a{}", "b".repeat(40))));
        assert!(is_semver("1.0.0"));
        assert!(!is_semver("1.0"));
        assert!(!is_semver("1..0"));
        assert!(!is_semver("1.0.0-rc"));
        assert!(is_command("ab"));
        assert!(!is_command("a"));
        assert!(!is_command("track-it"));
        assert!(is_code("AMBIGUOUS_SUBMIT_LOGIN"));
        assert!(!is_code("ambiguous"));
        assert!(!is_code("_X"));
        assert!(!is_code(""));
    }

    #[test]
    fn templates() {
        assert_eq!(template_fields("{runId}:login"), Some(vec!["runId"]));
        assert_eq!(
            template_fields("{runId}:export:{format}"),
            Some(vec!["runId", "format"])
        );
        assert_eq!(template_fields("plain"), Some(vec![]));
        assert_eq!(template_fields("{runId"), None);
        assert_eq!(template_fields("runId}"), None);
        assert_eq!(template_fields("{}"), None);
        assert_eq!(template_fields("{a{b}"), None);
        assert_eq!(template_fields("}{runId}"), None);
        assert_eq!(template_fields("{1x}"), None);
    }
}
