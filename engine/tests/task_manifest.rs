//! The task manifest (DAF v3 milestone M0b): the loader's rules, the generated transition
//! table and the generated conformance cases. No database is needed.
//!
//! Fixtures are shared with `contracts/tests/test_task_manifest.py`:
//! `contracts/task-manifest/v1/examples/<task>/` (spec 09 worked examples A and B, with the
//! files their v3 blocks refer to and the names their plugin would provide) and
//! `contracts/task-manifest/v1/invalid/` (a patch on an example plus the rules it breaks).
//! `UPDATE_CONTRACT_FIXTURES=1` rewrites `tasks/courier-tracking/transitions.json`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use courier_engine::task::conformance::{self, BUDGET_MARGIN_MS};
use courier_engine::task::courier;
use courier_engine::task::graph::{self, Facts, Guard, State, TransitionError};
use courier_engine::task::load::{load_dir, load_str, parse};
use courier_engine::task::rules::{Context, PluginNames};
use rand::{Rng, RngExt, SeedableRng};
use serde_json::{Value, json};

const UPDATE_VAR: &str = "UPDATE_CONTRACT_FIXTURES";

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn v1() -> PathBuf {
    repo().join("contracts/task-manifest/v1")
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn plugin_of(example: &str) -> PluginNames {
    let p = read_json(&v1().join("examples").join(example).join("plugin.json"));
    let list = |k: &str| -> BTreeSet<String> {
        p[k].as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    };
    PluginNames {
        handlers: list("handlers"),
        resume: list("resume"),
        validators: list("validators"),
        adapters: list("adapters"),
        parsers: list("parsers"),
        migrations: list("migrations"),
    }
}

/// A copy of an example's directory with `task.json` replaced, removed when dropped.
struct TaskDir(PathBuf);

impl TaskDir {
    fn new(example: &str, manifest: &Value) -> Self {
        let dir = std::env::temp_dir().join(format!("daf-task-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        for entry in std::fs::read_dir(v1().join("examples").join(example)).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), dir.join(entry.file_name())).unwrap();
        }
        std::fs::write(
            dir.join("task.json"),
            serde_json::to_string_pretty(manifest).unwrap(),
        )
        .unwrap();
        TaskDir(dir)
    }
}

impl Drop for TaskDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn apply(mut manifest: Value, patch: &[Value]) -> Value {
    for op in patch {
        let path = op["path"].as_array().unwrap();
        let (last, parents) = path.split_last().unwrap();
        let mut node = &mut manifest;
        for key in parents {
            node = match key {
                Value::String(k) => node.get_mut(k.as_str()).unwrap(),
                Value::Number(n) => node.get_mut(n.as_u64().unwrap() as usize).unwrap(),
                _ => panic!("bad path"),
            };
        }
        match (op["op"].as_str().unwrap(), last) {
            ("set", Value::String(k)) => {
                node[k.as_str()] = op["value"].clone();
            }
            ("set", Value::Number(n)) => {
                node[n.as_u64().unwrap() as usize] = op["value"].clone();
            }
            ("remove", Value::String(k)) => {
                node.as_object_mut().unwrap().remove(k.as_str()).unwrap();
            }
            ("remove", Value::Number(n)) => {
                node.as_array_mut()
                    .unwrap()
                    .remove(n.as_u64().unwrap() as usize);
            }
            other => panic!("unknown op {other:?}"),
        }
    }
    manifest
}

fn example(name: &str) -> Value {
    read_json(&v1().join("examples").join(name).join("task.json"))
}

// ---------------------------------------------------------------------------- courier task

#[test]
fn the_courier_manifest_passes_every_rule() {
    let m = courier::load().unwrap_or_else(|f| panic!("{f}"));
    assert_eq!(m.id, "courier-tracking");
    // The telemetry envelope records the same task version.
    assert_eq!(m.version, courier_engine::observe::env::TASK_VERSION);
}

#[test]
fn the_courier_conformance_cases_pass() {
    let m = courier::load().unwrap();
    let suite = conformance::generate(m);
    let failures = conformance::run(m, &suite);
    assert!(failures.is_empty(), "{failures:#?}");
    assert_eq!(suite.tables.len(), 1);
    // DAF Phase 5: one hold point (before_delivery), its outcomes generated as cases.
    assert!(
        !suite.hold.is_empty(),
        "the courier task holds before delivery"
    );
    let submits: Vec<_> = suite
        .single_submit
        .iter()
        .map(|s| (s.stage.as_str(), s.step.as_deref()))
        .collect();
    assert_eq!(submits, [("lookup", Some("submit_answer"))]);
    assert_eq!(suite.single_submit[0].ambiguous_code, "AMBIGUOUS_LOOKUP");
    assert_eq!(suite.retry_scope.len(), 1);
    // Nothing of 09 §19 is dropped: what this layer cannot run is listed.
    let kinds: BTreeSet<&str> = suite.pending.iter().map(|p| p.kind).collect();
    assert_eq!(
        kinds,
        BTreeSet::from([
            "single_submit",
            "retry_scope",
            "outbox",
            "kill_switch",
            "zero_model_calls",
            "secret_grep"
        ])
    );
}

#[test]
fn the_published_transition_table_is_current() {
    let m = courier::load().unwrap();
    let published = graph::publish(m, &graph::generate(m));
    let path = repo().join("tasks/courier-tracking/transitions.json");
    if std::env::var_os(UPDATE_VAR).is_some() {
        assert!(
            std::env::var_os("CI").is_none(),
            "{UPDATE_VAR} is set in CI"
        );
        std::fs::write(&path, &published).unwrap();
    }
    let on_disk = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        on_disk == published,
        "tasks/courier-tracking/transitions.json is not what task.json generates; run `make update-contract-fixtures`"
    );
    // It is valid JSON, one table per request type.
    let v: Value = serde_json::from_str(&on_disk).unwrap();
    assert_eq!(v["taskId"], "courier-tracking");
    assert!(v["requestTypes"]["track"].as_array().unwrap().len() > 20);
}

#[test]
fn the_courier_table_refuses_what_the_graph_does_not_allow() {
    let m = courier::load().unwrap();
    let tables = graph::generate(m);
    let t = &tables["track"];
    let s = |x: &str| x.parse::<State>().unwrap();
    let none = Facts::default();

    // The path, one stage after the other.
    t.check(&s("created"), &s("running:queue"), &none).unwrap();
    t.check(&s("running:queue"), &s("running:lookup"), &none)
        .unwrap();
    t.check(&s("running:lookup"), &s("waiting_input:lookup"), &none)
        .unwrap();
    t.check(&s("waiting_input:lookup"), &s("running:lookup"), &none)
        .unwrap();
    t.check(&s("running:lookup"), &s("validated_undelivered"), &none)
        .unwrap();
    t.check(&s("validated_undelivered"), &s("delivering"), &none)
        .unwrap();

    // Invalid transitions throw.
    for (from, to) in [
        ("created", "complete"),
        ("created", "running:lookup"),
        ("running:lookup", "delivering"),
        ("running:queue", "validated_undelivered"),
        ("waiting_input:lookup", "complete"),
        ("complete", "running:queue"),
        ("ended_external:BLOCKED", "running:queue"),
        ("agent_review_required", "running:lookup"),
        ("agent_review_required", "ended_external:UNKNOWN"),
        ("delivering", "disabled"),
    ] {
        let err = t.check(&s(from), &s(to), &none).unwrap_err();
        assert!(
            matches!(err, TransitionError::NotAllowed { .. }),
            "{from} → {to}: {err}"
        );
    }
    // A state of another task is unknown here.
    assert!(matches!(
        t.check(
            &s("running:submit_login"),
            &s("agent_review_required"),
            &none
        ),
        Err(TransitionError::UnknownState(_))
    ));

    // `complete` needs receipts and cleanup, both.
    for facts in [
        Facts::default(),
        Facts {
            all_receipts: true,
            ..Facts::default()
        },
        Facts {
            cleanup_recorded: true,
            ..Facts::default()
        },
    ] {
        assert!(matches!(
            t.check(&s("delivering"), &s("complete"), &facts),
            Err(TransitionError::GuardNotMet {
                guard: Guard::ReceiptsAndCleanup,
                ..
            })
        ));
    }
    let done = Facts {
        all_receipts: true,
        cleanup_recorded: true,
        ..Facts::default()
    };
    t.check(&s("delivering"), &s("complete"), &done).unwrap();

    // A retry starts the queue again, from the lookup or from a challenge, only when allowed.
    let retry = Facts {
        retry_allowed: true,
        ..Facts::default()
    };
    for from in ["running:queue", "running:lookup", "waiting_input:lookup"] {
        assert!(matches!(
            t.check(&s(from), &s("running:queue"), &none),
            Err(TransitionError::GuardNotMet {
                guard: Guard::RetryAllowed,
                ..
            })
        ));
        t.check(&s(from), &s("running:queue"), &retry).unwrap();
    }

    // Every non-terminal state reaches review; review leaves only by resume, park, close
    // or clear.
    let reach = t.reaching(&State::AgentReviewRequired);
    for st in t.states().iter().filter(|st| !st.is_terminal()) {
        assert!(reach.contains(st), "{st}");
    }
    let exits: BTreeSet<String> = t.edges[&State::AgentReviewRequired]
        .keys()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        exits,
        BTreeSet::from(["resuming", "parked", "closed", "cleared"].map(String::from))
    );
}

#[test]
fn rule_6_finds_a_name_the_plugin_lacks() {
    let mut plugin = courier::plugin();
    plugin.handlers.remove("lookup");
    plugin.validators.remove("shipmentMatches");
    let cx = Context {
        plugin: Some(plugin),
        ..Context::default()
    };
    let fault = load_str(courier::MANIFEST_JSON, &cx).unwrap_err();
    assert_eq!(fault.rules(), [6]);
    let at: Vec<&str> = fault.faults.iter().map(|f| f.at.as_str()).collect();
    assert_eq!(
        at,
        [
            "artifacts.tracking_result.validators",
            "stages.lookup.handler"
        ]
    );
}

#[test]
fn a_repeated_key_is_a_config_fault() {
    let text = courier::MANIFEST_JSON.replacen(
        "\"stages\": {",
        "\"stages\": {\n    \"queue\": { \"handler\": \"x\", \"next\": [], \"budgetMs\": 1 },",
        1,
    );
    let fault = parse(&text).unwrap_err();
    assert_eq!(fault.rules(), [0]);
    assert!(
        fault.to_string().contains("duplicate key `queue`"),
        "{fault}"
    );
    assert!(fault.to_string().starts_with("CONFIG_FAULT"));
}

// ---------------------------------------------------------------------------- worked examples

fn load_example(name: &str, separated: bool) -> courier_engine::task::manifest::Manifest {
    let dir = v1().join("examples").join(name);
    load_dir(&dir, Some(plugin_of(name)), separated)
        .unwrap_or_else(|f| panic!("{name}: {f}"))
        .0
}

#[test]
fn worked_example_b_loads_and_conforms() {
    let m = load_example("supplier-report", true);
    let suite = conformance::generate(&m);
    // One hold point (before_delivery, no live session): continue, abort, timeout.
    assert_eq!(suite.hold.len(), 3);
    assert_eq!(suite.single_submit.len(), 2);
    let failures = conformance::run(&m, &suite);
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn worked_example_a_loads_and_its_generated_tests_find_two_budget_gaps() {
    let m = load_example("portal-statement", true);
    let suite = conformance::generate(&m);
    // statement: after_authentication (live) 4 + after_artifact_validated (live) 4 +
    // before_delivery (idle) 3; balance: the same three hold points.
    assert_eq!(suite.hold.len(), 22);
    let failures = conformance::run(&m, &suite);
    // The reference implementation's own budgets (09 §20) leave no margin in two places:
    // the challenge stage's budget equals the input timeout alone, before card delivery,
    // and the statement delivery stage's budget equals its two receipts' budgets.
    let cases: Vec<&str> = failures.iter().map(|f| f.case.as_str()).collect();
    assert_eq!(
        cases,
        [
            "budget: stages.await_challenge.budgetMs > human input timeout + card delivery",
            "budget: stages.deliver.budgetMs > receipts of statement",
        ],
        "{failures:#?}"
    );
    assert_eq!(BUDGET_MARGIN_MS, 1_000);
}

#[test]
fn hold_outcomes_follow_the_routes() {
    let m = load_example("portal-statement", true);
    let suite = conformance::generate(&m);
    let abort = suite
        .hold
        .iter()
        .find(|c| {
            c.request_type == "statement"
                && c.hold_point == "before_delivery"
                && c.outcome == conformance::HoldOutcome::Abort
        })
        .unwrap();
    assert_eq!(abort.expected.final_state, State::HeldAborted);
    assert_eq!(abort.expected.wakes, 0);
    let cont = suite
        .hold
        .iter()
        .find(|c| {
            c.request_type == "statement"
                && c.hold_point == "before_delivery"
                && c.outcome == conformance::HoldOutcome::Continue
        })
        .unwrap();
    // chat:statement always; email:statement only with deliveryMode email.
    assert_eq!(cont.expected.delivered, 1);

    // A manifest whose route wakes the agent after an abort fails the generated hold test.
    let mut v = example("portal-statement");
    v["exceptions"]["routes"]["HELD_ABORTED"] =
        json!({"disposition": "agent", "wake": "always", "allowedAgentActions": ["inspect"]});
    let dir = TaskDir::new("portal-statement", &v);
    let (m, _) = load_dir(&dir.0, Some(plugin_of("portal-statement")), true).unwrap();
    let failures = conformance::run(&m, &conformance::generate(&m));
    let holds: Vec<_> = failures
        .iter()
        .filter(|f| f.case.contains("Abort"))
        .collect();
    assert_eq!(
        holds.len(),
        6,
        "every abort case of both request types: {failures:#?}"
    );
}

#[test]
fn the_held_guard_refuses_an_abort_after_delivery_started() {
    let m = load_example("supplier-report", true);
    let t = &graph::generate(&m)["weekly"];
    let held = State::Held("before_delivery".into());
    assert!(matches!(
        t.check(&held, &State::HeldAborted, &Facts::default()),
        Err(TransitionError::GuardNotMet {
            guard: Guard::NothingDelivered,
            ..
        })
    ));
    let undelivered = Facts {
        nothing_delivered: true,
        ..Facts::default()
    };
    t.check(&held, &State::HeldAborted, &undelivered).unwrap();
    t.check(&held, &State::HeldTimeout, &undelivered).unwrap();
}

// ---------------------------------------------------------------------------- invalid cases

#[test]
fn every_invalid_case_breaks_exactly_its_rules() {
    let expectations = read_json(&v1().join("invalid/_expectations.json"));
    let mut seen = 0;
    for entry in std::fs::read_dir(v1().join("invalid")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_stem().unwrap().to_str().unwrap().to_string();
        if name.starts_with('_') {
            continue;
        }
        seen += 1;
        let case = read_json(&path);
        let base = case["base"].as_str().unwrap();
        let manifest = apply(example(base), case["patch"].as_array().unwrap());
        let dir = TaskDir::new(base, &manifest);
        let separated = case["agentSeparated"].as_bool().unwrap();
        let fault = load_dir(&dir.0, Some(plugin_of(base)), separated)
            .map(|_| ())
            .expect_err(&name);
        let expected: Vec<u8> = expectations[&name]["rules"]
            .as_array()
            .unwrap_or_else(|| panic!("{name} has no expectation"))
            .iter()
            .map(|r| r.as_u64().unwrap() as u8)
            .collect();
        assert_eq!(fault.rules(), expected, "{name}: {fault}");
    }
    assert_eq!(seen, expectations.as_object().unwrap().len());
}

// ---------------------------------------------------------------------------- property test

/// A random manifest: a chain of stages with random hold points, human inputs, retries,
/// irreversible stages and artifacts, two request types sharing a prefix. Not every one is
/// valid; the valid ones must generate a table where every non-terminal state reaches
/// review and `complete` is always guarded.
fn random_manifest(rng: &mut impl Rng) -> Value {
    let n = rng.random_range(1..7);
    let names: Vec<String> = (0..n).map(|i| format!("s{i}")).collect();
    let mut stages = serde_json::Map::new();
    let mut holds = serde_json::Map::new();
    let mut first_blocking: Option<usize> = None;
    for (i, name) in names.iter().enumerate() {
        let next = if i + 1 < n {
            json!([names[i + 1]])
        } else {
            json!(["$complete"])
        };
        let mut s = json!({"handler": "h", "next": next, "budgetMs": 1000});
        if rng.random_bool(0.3) {
            s["irreversible"] = json!(true);
            s["idempotencyKey"] = json!(format!("{{runId}}:{name}"));
        }
        if rng.random_bool(0.3) {
            s["humanInput"] = json!("input");
        }
        let blocking = s.get("irreversible").is_some() || s.get("humanInput").is_some();
        if !blocking && first_blocking.is_none() && rng.random_bool(0.5) {
            s["retry"] = json!({"maxAttempts": rng.random_range(2..=5)});
        }
        if blocking && first_blocking.is_none() {
            first_blocking = Some(i);
        }
        if rng.random_bool(0.3) {
            let h = format!("h{i}");
            let live = rng.random_bool(0.5);
            holds.insert(
                h.clone(),
                json!({"sessionActive": live, "maxHoldMs": 1000, "probe": "p"}),
            );
            s["holdPoint"] = json!(h);
        }
        if rng.random_bool(0.3) {
            s["checkpoint"] = json!({"resumable": "same_session"});
        }
        stages.insert(name.clone(), s);
    }
    let mut routes = serde_json::Map::new();
    for code in courier_engine::task::rules::TAXONOMY {
        routes.insert(code.to_string(), json!({"disposition": "message_only"}));
    }
    if stages.values().any(|s| s.get("irreversible").is_some()) {
        routes.insert(
            "AMBIGUOUS_*".into(),
            json!({"disposition": "agent", "allowedAgentActions": ["inspect"]}),
        );
    }
    routes.insert(
        "HELD_ABORTED".into(),
        json!({"disposition": "closed", "wake": "never"}),
    );
    routes.insert(
        "HELD_TIMEOUT".into(),
        json!({"disposition": "closed", "wake": "never"}),
    );
    let producer = &names[rng.random_range(0..n)];
    json!({
        "schemaVersion": 1, "id": "random-task", "version": "1.0.0",
        "requestTypes": {"a": {"path": names, "parameters": {}}},
        "triggers": [{"kind": "api", "endpoint": "e"}],
        "authorisation": {"allowListRef": "x", "checkpoints": []},
        "resources": [],
        "stages": stages,
        "humanInputs": {"input": {"kind": "otp", "channel": "c", "binding": ["sender_is_conversation", "allow_listed", "run", "card_reply", "provider_timestamp", "one_use"], "maxAgeMs": 1000, "format": "f"}},
        "holdPoints": holds,
        "artifacts": {"out": {"producedBy": producer, "validators": ["v"]}},
        "delivery": [{"key": "k", "target": "api", "artifacts": ["out"], "receipt": {"required": true, "proofFields": ["id"], "budgetMs": 10}}],
        "cleanup": [],
        "exceptions": {"routes": routes},
        "budgets": {"commandToStartMs": 1, "runMaxMs": 1}
    })
}

#[test]
fn generated_tables_always_reach_review_and_guard_complete() {
    let mut rng = rand::rngs::StdRng::seed_from_u64(0x0DAF_0B00);
    let mut valid = 0;
    for _ in 0..400 {
        let v = random_manifest(&mut rng);
        let Ok(m) = load_str(&v.to_string(), &Context::default()) else {
            continue;
        };
        valid += 1;
        let suite = conformance::generate(&m);
        let failures: Vec<_> = conformance::run(&m, &suite)
            .into_iter()
            .filter(|f| !f.case.starts_with("budget:"))
            .collect();
        assert!(failures.is_empty(), "{v}\n{failures:#?}");
    }
    assert!(
        valid >= 200,
        "only {valid} valid manifests: the generator is too strict"
    );
}
