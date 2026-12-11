//! Conformance tests generated from the manifest (spec 09 §19).
//!
//! [`generate`] turns a valid manifest into data: the cases every task must pass.
//! [`run`] executes those this milestone can execute on their own and returns every
//! failure. Cases that need machinery outside the task layer (the submission journal, the
//! outbox, the kill switch, a mock model) are listed in [`Suite::pending`] with the part that
//! runs them, so nothing in 09 §19 is silently skipped.

use std::collections::BTreeMap;

use serde::Serialize;

use super::graph::{Facts, State, Table, generate as generate_tables, retry_scope};
use super::manifest::{Disposition, Manifest, Wake};
use super::rules::{AMBIGUOUS_ANY, irreversible_stages};

/// Every caller budget must exceed its callee's worst case by at least this much.
pub const BUDGET_MARGIN_MS: u64 = 1_000;

/// The core handler that runs the outbox (09 §6). Its stage's budget covers the receipts.
pub const OUTBOX_HANDLER: &str = "outbox";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldOutcome {
    Continue,
    Abort,
    Timeout,
    SessionExpiry,
}

/// What a run looks like at its end (09 §19 hold test).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunEnd {
    pub final_state: State,
    pub delivered: usize,
    pub review_marker: bool,
    pub wakes: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HoldCase {
    pub request_type: String,
    pub hold_point: String,
    pub after_stage: String,
    pub outcome: HoldOutcome,
    pub expected: RunEnd,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitCase {
    pub stage: String,
    /// The irreversible step, when the action is a step of the stage.
    pub step: Option<String>,
    pub idempotency_key: String,
    pub max_submissions: u32,
    pub ambiguous_code: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryCase {
    pub request_type: String,
    pub stage: String,
    pub max_attempts: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetCheck {
    pub name: String,
    pub caller_ms: u64,
    pub callee_worst_ms: u64,
}

impl BudgetCheck {
    pub fn passes(&self) -> bool {
        self.caller_ms > self.callee_worst_ms.saturating_add(BUDGET_MARGIN_MS)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingCase {
    pub kind: &'static str,
    pub subject: String,
    pub runs_in: &'static str,
}

/// The generated suite of one task.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Suite {
    #[serde(skip)]
    pub tables: BTreeMap<String, Table>,
    pub hold: Vec<HoldCase>,
    pub single_submit: Vec<SubmitCase>,
    pub retry_scope: Vec<RetryCase>,
    pub budget: Vec<BudgetCheck>,
    pub pending: Vec<PendingCase>,
}

/// The delivery entries a request type sends with default parameters: those for the
/// request type without a `when` predicate (a predicate depends on the run's parameters).
pub fn default_deliveries(m: &Manifest, request_type: &str) -> usize {
    m.delivery
        .iter()
        .filter(|d| d.when.is_none())
        .filter(|d| {
            d.request_types
                .as_ref()
                .is_none_or(|l| l.iter().any(|r| r == request_type))
        })
        .count()
}

/// Where an exception with `code` takes the run (09 §8), with the review marker and agent
/// wakes it causes on its first occurrence. `auto_retry` is reported as review here: the
/// caller decides a retry before routing (09 §3.5), so routing means the retry was refused.
pub fn route_outcome(m: &Manifest, code: &str) -> RunEnd {
    let routes = &m.exceptions.routes;
    let route = routes
        .get(code)
        .or_else(|| {
            code.starts_with("AMBIGUOUS_")
                .then(|| routes.get(AMBIGUOUS_ANY))
                .flatten()
        })
        .or_else(|| routes.get("UNKNOWN"));
    let Some(route) = route else {
        // Rule 7 makes UNKNOWN mandatory; a manifest without it never gets here.
        return RunEnd {
            final_state: State::AgentReviewRequired,
            delivered: 0,
            review_marker: true,
            wakes: 1,
        };
    };
    let to_agent = matches!(
        route.disposition,
        Disposition::Agent | Disposition::AutoRetry
    );
    let final_state = match route.disposition {
        Disposition::Agent | Disposition::AutoRetry => State::AgentReviewRequired,
        Disposition::Closed if code == "HELD_ABORTED" => State::HeldAborted,
        Disposition::Closed if code == "HELD_TIMEOUT" => State::HeldTimeout,
        _ => State::EndedExternal(code.to_string()),
    };
    let wake = route
        .wake
        .unwrap_or(if to_agent { Wake::Always } else { Wake::Never });
    RunEnd {
        final_state,
        delivered: 0,
        review_marker: to_agent,
        wakes: u32::from(wake == Wake::Always),
    }
}

pub fn generate(m: &Manifest) -> Suite {
    let tables = generate_tables(m);
    let mut suite = Suite {
        tables,
        hold: Vec::new(),
        single_submit: Vec::new(),
        retry_scope: Vec::new(),
        budget: Vec::new(),
        pending: Vec::new(),
    };

    // Hold tests: request type × hold point × outcome.
    for (rt_name, rt) in m.request_types.iter() {
        for s in &rt.path {
            let Some(h) = m.stages.get(s).and_then(|st| st.hold_point.clone()) else {
                continue;
            };
            let session_active = m.hold_points.get(&h).is_some_and(|hp| hp.session_active);
            let mut outcomes = vec![
                HoldOutcome::Continue,
                HoldOutcome::Abort,
                HoldOutcome::Timeout,
            ];
            // A session can only expire during a hold that keeps one live.
            if session_active {
                outcomes.push(HoldOutcome::SessionExpiry);
            }
            for outcome in outcomes {
                let expected = match outcome {
                    HoldOutcome::Continue => RunEnd {
                        final_state: State::Complete,
                        delivered: default_deliveries(m, rt_name),
                        review_marker: false,
                        wakes: 0,
                    },
                    HoldOutcome::Abort => RunEnd {
                        final_state: State::HeldAborted,
                        delivered: 0,
                        review_marker: false,
                        wakes: 0,
                    },
                    HoldOutcome::Timeout => RunEnd {
                        final_state: State::HeldTimeout,
                        delivered: 0,
                        review_marker: false,
                        wakes: 0,
                    },
                    HoldOutcome::SessionExpiry => RunEnd {
                        final_state: State::EndedExternal("SESSION_EXPIRED".into()),
                        delivered: 0,
                        review_marker: false,
                        wakes: 0,
                    },
                };
                suite.hold.push(HoldCase {
                    request_type: rt_name.clone(),
                    hold_point: h.clone(),
                    after_stage: s.clone(),
                    outcome,
                    expected,
                });
            }
        }
    }

    // Single-submit tests: one per irreversible stage or step.
    for name in irreversible_stages(m) {
        let Some(stage) = m.stages.get(name) else {
            continue;
        };
        let key = stage.idempotency_key.clone().unwrap_or_default();
        let ambiguous_code = super::rules::ambiguous_code(name);
        if stage.irreversible {
            suite.single_submit.push(SubmitCase {
                stage: name.to_string(),
                step: None,
                idempotency_key: key.clone(),
                max_submissions: stage.max_submissions(),
                ambiguous_code: ambiguous_code.clone(),
            });
        }
        for (step, _st) in stage.steps.iter().filter(|(_, st)| st.irreversible) {
            suite.single_submit.push(SubmitCase {
                stage: name.to_string(),
                step: Some(step.clone()),
                idempotency_key: format!("{key}:{step}"),
                max_submissions: stage.max_submissions(),
                ambiguous_code: ambiguous_code.clone(),
            });
        }
    }

    // Retry-scope tests: every retrying stage on every path.
    for (rt_name, rt) in m.request_types.iter() {
        for s in &rt.path {
            if let Some(r) = m.stages.get(s).and_then(|st| st.retry.as_ref())
                && r.max_attempts > 1
            {
                suite.retry_scope.push(RetryCase {
                    request_type: rt_name.clone(),
                    stage: s.clone(),
                    max_attempts: r.max_attempts,
                });
            }
        }
    }

    suite.budget = budget_checks(m);

    let irreversible: Vec<&str> = irreversible_stages(m);
    for s in &suite.single_submit {
        let subject = match &s.step {
            Some(step) => format!("{}.{step}", s.stage),
            None => s.stage.clone(),
        };
        suite.pending.push(PendingCase {
            kind: "single_submit",
            subject,
            runs_in: "engine/tests/stage_machine.rs (the database's journal and retry rules)",
        });
    }
    for r in &suite.retry_scope {
        suite.pending.push(PendingCase {
            kind: "retry_scope",
            subject: format!("{}/{}", r.request_type, r.stage),
            runs_in: "engine/tests/stage_machine.rs (the database's journal and retry rules)",
        });
    }
    for d in &m.delivery {
        suite.pending.push(PendingCase {
            kind: "outbox",
            subject: d.key.clone(),
            runs_in: "the delivery and cleanup milestone (M6)",
        });
    }
    for s in irreversible {
        suite.pending.push(PendingCase {
            kind: "kill_switch",
            subject: s.to_string(),
            runs_in: "the delivery and cleanup milestone (M6)",
        });
    }
    suite.pending.push(PendingCase {
        kind: "zero_model_calls",
        subject: "happy path".into(),
        runs_in: "the end-to-end tests",
    });
    suite.pending.push(PendingCase {
        kind: "secret_grep",
        subject: "run records, journals, handoffs, logs".into(),
        runs_in: "the telemetry privacy scan (Phase 1)",
    });
    suite
}

/// 09 §2 `budgets`: each caller budget exceeds its callee's worst case plus a margin.
/// Human think time (a human input's own timeout, and holds) is not machine time and is
/// left out of the run budget, as in the latency metrics of 09 §16.
pub fn budget_checks(m: &Manifest) -> Vec<BudgetCheck> {
    let mut checks = Vec::new();
    if let Some(fast) = m.budgets.fast_preflight_ms {
        checks.push(BudgetCheck {
            name: "commandToStartMs > fastPreflightMs".into(),
            caller_ms: m.budgets.command_to_start_ms,
            callee_worst_ms: fast,
        });
    }
    for (name, s) in m.stages.iter() {
        if let Some(h) = s.human_input.as_ref().and_then(|h| m.human_inputs.get(h))
            && let Some(timeout) = h.timeout_ms
        {
            checks.push(BudgetCheck {
                name: format!("stages.{name}.budgetMs > human input timeout + card delivery"),
                caller_ms: s.budget_ms,
                callee_worst_ms: timeout.saturating_add(h.card_delivery_budget_ms.unwrap_or(0)),
            });
        }
    }
    for (rt_name, rt) in m.request_types.iter() {
        for s in &rt.path {
            let Some(stage) = m.stages.get(s) else {
                continue;
            };
            if stage.handler == OUTBOX_HANDLER {
                let receipts: u64 = m
                    .delivery
                    .iter()
                    .filter(|d| {
                        d.request_types
                            .as_ref()
                            .is_none_or(|l| l.iter().any(|r| r == rt_name))
                    })
                    .map(|d| d.receipt.as_ref().and_then(|r| r.budget_ms).unwrap_or(0))
                    .sum();
                checks.push(BudgetCheck {
                    name: format!("stages.{s}.budgetMs > receipts of {rt_name}"),
                    caller_ms: stage.budget_ms,
                    callee_worst_ms: receipts,
                });
            }
        }
        // Machine time of one stage: its budget less a person's think time.
        let machine = |s: &str| -> u64 {
            let Some(stage) = m.stages.get(s) else {
                return 0;
            };
            let human = stage
                .human_input
                .as_ref()
                .and_then(|h| m.human_inputs.get(h))
                .and_then(|h| h.timeout_ms)
                .unwrap_or(0);
            stage.budget_ms.saturating_sub(human)
        };
        let mut worst: u64 = 0;
        let mut i = 0;
        while i < rt.path.len() {
            let retry = m
                .stages
                .get(&rt.path[i])
                .and_then(|s| s.retry.as_ref())
                .filter(|r| r.max_attempts > 1);
            match retry {
                // A retry runs its whole scope again, after a back-off.
                Some(r) => {
                    let scope = retry_scope(m, &rt.path, i);
                    let once = scope
                        .iter()
                        .map(|s| machine(s))
                        .fold(0u64, u64::saturating_add);
                    let waits = (1..r.max_attempts as usize)
                        .map(|k| {
                            r.backoff_ms
                                .get(k - 1)
                                .or(r.backoff_ms.last())
                                .copied()
                                .unwrap_or(0)
                        })
                        .fold(0u64, u64::saturating_add);
                    worst = worst
                        .saturating_add(once.saturating_mul(u64::from(r.max_attempts)))
                        .saturating_add(waits);
                    i += scope.len();
                }
                None => {
                    worst = worst.saturating_add(machine(&rt.path[i]));
                    i += 1;
                }
            }
        }
        checks.push(BudgetCheck {
            name: format!("budgets.runMaxMs > machine time of {rt_name}"),
            caller_ms: m.budgets.run_max_ms,
            callee_worst_ms: worst,
        });
    }
    checks
}

/// A failed conformance case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub case: String,
    pub detail: String,
}

/// Walks a request type's path to the hold under test and applies the outcome, checking
/// every transition against the generated table.
fn simulate_hold(m: &Manifest, table: &Table, case: &HoldCase) -> Result<RunEnd, String> {
    let rt = &m.request_types[&case.request_type];
    let last_producer = rt.path.iter().rposition(|s| {
        m.artifacts.values().any(|a| {
            a.produced_by == *s
                && a.request_types
                    .as_ref()
                    .is_none_or(|l| l.contains(&case.request_type))
        })
    });
    let mut state = State::Created;
    let step = |to: State, facts: Facts, state: &mut State| -> Result<(), String> {
        table.check(state, &to, &facts).map_err(|e| e.to_string())?;
        *state = to;
        Ok(())
    };
    let none = Facts::default();
    for (i, s) in rt.path.iter().enumerate() {
        step(State::Running(s.clone()), none, &mut state)?;
        if Some(i) == last_producer {
            step(State::ValidatedUndelivered, none, &mut state)?;
        }
        if *s == case.after_stage {
            step(State::Held(case.hold_point.clone()), none, &mut state)?;
            let nothing_delivered = Facts {
                nothing_delivered: true,
                ..Facts::default()
            };
            let code = match case.outcome {
                HoldOutcome::Continue => continue,
                HoldOutcome::Abort => "HELD_ABORTED",
                HoldOutcome::Timeout => "HELD_TIMEOUT",
                HoldOutcome::SessionExpiry => "SESSION_EXPIRED",
            };
            let end = route_outcome(m, code);
            step(end.final_state.clone(), nothing_delivered, &mut state)?;
            return Ok(end);
        }
    }
    step(State::Delivering, none, &mut state)?;
    let done = Facts {
        all_receipts: true,
        cleanup_recorded: true,
        ..Facts::default()
    };
    step(State::Complete, done, &mut state)?;
    Ok(RunEnd {
        final_state: state,
        delivered: default_deliveries(m, &case.request_type),
        review_marker: false,
        wakes: 0,
    })
}

/// Runs the cases this layer can run alone: the transition table (legal pass, illegal throw,
/// review reachable, `complete` guarded), the hold tests and the budget checks.
pub fn run(m: &Manifest, suite: &Suite) -> Vec<Failure> {
    let mut failures = Vec::new();
    let mut fail = |case: String, detail: String| failures.push(Failure { case, detail });

    for (rt, table) in &suite.tables {
        let states = table.states();
        let review_reach = table.reaching(&State::AgentReviewRequired);
        // Every non-terminal state reaches review.
        for s in states.iter().filter(|s| !s.is_terminal()) {
            if !review_reach.contains(s) {
                fail(
                    format!("{rt}: reach review"),
                    format!("{s} cannot reach agent_review_required"),
                );
            }
        }
        for from in &states {
            for to in &states {
                let all = Facts {
                    all_receipts: true,
                    cleanup_recorded: true,
                    nothing_delivered: true,
                    retry_allowed: true,
                    checkpoint_resumable: true,
                };
                let to_concrete = match to {
                    State::EndedExternal(_) => State::EndedExternal("EXTERNAL_ERROR".into()),
                    other => other.clone(),
                };
                match table.guard(from, to) {
                    // Legal: passes with its guard proven, fails without.
                    Some(guard) => {
                        if let Err(e) = table.check(from, &to_concrete, &all) {
                            fail(format!("{rt}: legal {from} → {to}"), e.to_string());
                        }
                        if guard.is_some()
                            && table.check(from, &to_concrete, &Facts::default()).is_ok()
                        {
                            fail(
                                format!("{rt}: guard {from} → {to}"),
                                "passed without its guard".into(),
                            );
                        }
                    }
                    // Illegal: throws even with every fact proven.
                    None => {
                        if table.check(from, &to_concrete, &all).is_ok() {
                            fail(format!("{rt}: illegal {from} → {to}"), "was allowed".into());
                        }
                    }
                }
            }
        }
        // `complete` is reachable only through the receipts-and-cleanup guard.
        for (from, to) in &table.edges {
            if let Some(g) = to.get(&State::Complete)
                && *g != Some(super::graph::Guard::ReceiptsAndCleanup)
            {
                fail(
                    format!("{rt}: complete guarded"),
                    format!("{from} → complete is not guarded by receipts and cleanup"),
                );
            }
        }
        // Terminal states (but parked) have no way out.
        for s in states
            .iter()
            .filter(|s| s.is_terminal() && **s != State::Parked)
        {
            if table.edges.get(s).is_some_and(|t| !t.is_empty()) {
                fail(
                    format!("{rt}: terminal {s}"),
                    "has outgoing transitions".into(),
                );
            }
        }
    }

    for case in &suite.hold {
        let name = format!(
            "{}: hold {} ({:?})",
            case.request_type, case.hold_point, case.outcome
        );
        match suite.tables.get(&case.request_type) {
            None => fail(name, "no transition table".into()),
            Some(table) => match simulate_hold(m, table, case) {
                Err(e) => fail(name, e),
                Ok(end) if end != case.expected => {
                    fail(name, format!("ended {end:?}, expected {:?}", case.expected))
                }
                Ok(_) => {}
            },
        }
    }

    for b in &suite.budget {
        if !b.passes() {
            fail(
                format!("budget: {}", b.name),
                format!(
                    "{} ms is not more than {} ms + {BUDGET_MARGIN_MS} ms margin",
                    b.caller_ms, b.callee_worst_ms
                ),
            );
        }
    }
    failures
}
