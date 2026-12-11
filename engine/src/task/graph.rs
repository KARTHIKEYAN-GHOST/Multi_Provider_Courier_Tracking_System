//! The run-state machine, generated from the stage graph (spec 09 §3, 02 §4).
//!
//! Nobody writes the transition table by hand: [`generate`] derives one table per request
//! type from its path, and [`Table::check`] refuses every transition that is not in it. Two
//! kinds of transition carry a guard that the caller proves with [`Facts`]:
//! - into `complete`: every required outbox entry has a receipt **and** cleanup evidence
//!   is recorded (09 §3.2 "complete is reserved");
//! - `held:H → held_aborted | held_timeout`: no outbox entry is attempted or confirmed.
//!
//! Generated transitions, for a request type with path `s0 … sn`:
//! - `created → running:s0`;
//! - `running:si → running:si+1`; after the last artifact-producing stage the run passes
//!   `validated_undelivered` first; after `sn` it goes to `delivering`;
//! - a stage's hold point `H`: `→ held:H → (next | held_aborted | held_timeout)`;
//! - a stage's human input: `running:S ⇄ waiting_input:S`;
//! - a stage's retry policy (more than one attempt): from every stage of its scope (see
//!   [`retry_scope`]), `running:X` and `waiting_input:X` → `running:S` (guarded by
//!   [`Facts::retry_allowed`], 09 §3.5);
//! - `delivering → complete`;
//! - every non-terminal state → `agent_review_required`, `ended_external:<code>`, `cleared`
//!   (review itself only → `cleared` of these, 09 §3.3);
//! - `agent_review_required → resuming | parked | closed | cleared`;
//! - `resuming → running:T` where the stage before `T` has a resumable checkpoint, and
//!   `resuming → delivering | complete | parked`;
//! - `parked → resuming` (a new operator decision, 02 §4.1 note 1);
//! - the kill switch: `created`, `running:*`, `waiting_input:*`, `held:*`,
//!   `validated_undelivered` and `resuming` → `disabled` (09 §13).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use serde::Serialize;

use super::manifest::{Manifest, Resumable};
use super::rules::{COMPLETE, is_code};

/// A run state (09 §3.1, plus `closed` from 02 §4.1).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum State {
    Created,
    Running(String),
    WaitingInput(String),
    Held(String),
    ValidatedUndelivered,
    Delivering,
    AgentReviewRequired,
    Resuming,
    Complete,
    Parked,
    Closed,
    HeldAborted,
    HeldTimeout,
    /// `ended_external:<code>`. In a table the code is `*`: any code.
    EndedExternal(String),
    Cleared,
    Disabled,
}

impl State {
    /// Terminal states never change again; `parked` only through a new operator decision.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            State::Complete
                | State::Parked
                | State::Closed
                | State::HeldAborted
                | State::HeldTimeout
                | State::EndedExternal(_)
                | State::Cleared
                | State::Disabled
        )
    }

    /// The table key: `ended_external:<code>` collapses to `ended_external:*`.
    fn key(&self) -> State {
        match self {
            State::EndedExternal(_) => State::EndedExternal("*".into()),
            other => other.clone(),
        }
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            State::Created => f.write_str("created"),
            State::Running(s) => write!(f, "running:{s}"),
            State::WaitingInput(s) => write!(f, "waiting_input:{s}"),
            State::Held(h) => write!(f, "held:{h}"),
            State::ValidatedUndelivered => f.write_str("validated_undelivered"),
            State::Delivering => f.write_str("delivering"),
            State::AgentReviewRequired => f.write_str("agent_review_required"),
            State::Resuming => f.write_str("resuming"),
            State::Complete => f.write_str("complete"),
            State::Parked => f.write_str("parked"),
            State::Closed => f.write_str("closed"),
            State::HeldAborted => f.write_str("held_aborted"),
            State::HeldTimeout => f.write_str("held_timeout"),
            State::EndedExternal(c) => write!(f, "ended_external:{c}"),
            State::Cleared => f.write_str("cleared"),
            State::Disabled => f.write_str("disabled"),
        }
    }
}

impl FromStr for State {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let fixed = match s {
            "created" => Some(State::Created),
            "validated_undelivered" => Some(State::ValidatedUndelivered),
            "delivering" => Some(State::Delivering),
            "agent_review_required" => Some(State::AgentReviewRequired),
            "resuming" => Some(State::Resuming),
            "complete" => Some(State::Complete),
            "parked" => Some(State::Parked),
            "closed" => Some(State::Closed),
            "held_aborted" => Some(State::HeldAborted),
            "held_timeout" => Some(State::HeldTimeout),
            "cleared" => Some(State::Cleared),
            "disabled" => Some(State::Disabled),
            _ => None,
        };
        if let Some(state) = fixed {
            return Ok(state);
        }
        let (kind, arg) = s
            .split_once(':')
            .ok_or_else(|| format!("`{s}` is not a run state"))?;
        if arg.is_empty() {
            return Err(format!("`{s}` names no stage, hold point or code"));
        }
        match kind {
            "running" => Ok(State::Running(arg.into())),
            "waiting_input" => Ok(State::WaitingInput(arg.into())),
            "held" => Ok(State::Held(arg.into())),
            "ended_external" if arg == "*" || is_code(arg) => Ok(State::EndedExternal(arg.into())),
            _ => Err(format!("`{s}` is not a run state")),
        }
    }
}

impl Serialize for State {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// What a guarded transition needs proven.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Guard {
    /// Into `complete`: every required outbox entry has a receipt and cleanup evidence is
    /// recorded.
    ReceiptsAndCleanup,
    /// `held → held_aborted | held_timeout`: no outbox entry is attempted or confirmed.
    NothingDelivered,
    /// A retry: no irreversible intent in the journal, no consumed human input, no
    /// uncertain prompt delivery (09 §3.5), and attempts left.
    RetryAllowed,
    /// `resuming → running:T`: the checkpoint before `T` is resumable in this situation.
    CheckpointResumable,
}

/// The facts a caller proves for a guarded transition. Everything defaults to "not proven".
#[derive(Debug, Clone, Copy, Default)]
pub struct Facts {
    pub all_receipts: bool,
    pub cleanup_recorded: bool,
    pub nothing_delivered: bool,
    pub retry_allowed: bool,
    pub checkpoint_resumable: bool,
}

impl Facts {
    fn proves(&self, guard: Guard) -> bool {
        match guard {
            Guard::ReceiptsAndCleanup => self.all_receipts && self.cleanup_recorded,
            Guard::NothingDelivered => self.nothing_delivered,
            Guard::RetryAllowed => self.retry_allowed,
            Guard::CheckpointResumable => self.checkpoint_resumable,
        }
    }
}

/// A refused transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransitionError {
    /// The table has no such transition.
    NotAllowed { from: String, to: String },
    /// The transition exists, but its guard was not proven.
    GuardNotMet {
        from: String,
        to: String,
        guard: Guard,
    },
    /// A state that names a stage, hold point or code this request type does not have.
    UnknownState(String),
}

impl fmt::Display for TransitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransitionError::NotAllowed { from, to } => {
                write!(f, "invalid transition {from} → {to}")
            }
            TransitionError::GuardNotMet { from, to, guard } => {
                write!(
                    f,
                    "transition {from} → {to} needs {guard:?}, which was not proven"
                )
            }
            TransitionError::UnknownState(s) => write!(f, "unknown run state {s}"),
        }
    }
}

impl std::error::Error for TransitionError {}

/// The transition table of one request type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub request_type: String,
    /// `from → (to → guard)`; `None` is an unguarded transition.
    pub edges: BTreeMap<State, BTreeMap<State, Option<Guard>>>,
}

impl Table {
    /// Every state of the table (as keys: `ended_external:*`).
    pub fn states(&self) -> BTreeSet<State> {
        let mut states: BTreeSet<State> = self.edges.keys().cloned().collect();
        for to in self.edges.values() {
            states.extend(to.keys().cloned());
        }
        states
    }

    /// The guard of `from → to`, `Some(None)` for an unguarded transition, `None` when the
    /// table has no such transition.
    pub fn guard(&self, from: &State, to: &State) -> Option<Option<Guard>> {
        self.edges
            .get(&from.key())
            .and_then(|t| t.get(&to.key()))
            .copied()
    }

    /// Refuses every transition that is not in the table or whose guard is not proven.
    pub fn check(&self, from: &State, to: &State, facts: &Facts) -> Result<(), TransitionError> {
        let states = self.states();
        for s in [from, to] {
            if !states.contains(&s.key()) {
                return Err(TransitionError::UnknownState(s.to_string()));
            }
        }
        match self.guard(from, to) {
            None => Err(TransitionError::NotAllowed {
                from: from.to_string(),
                to: to.to_string(),
            }),
            Some(Some(guard)) if !facts.proves(guard) => Err(TransitionError::GuardNotMet {
                from: from.to_string(),
                to: to.to_string(),
                guard,
            }),
            Some(_) => Ok(()),
        }
    }

    /// Every state from which `target` can be reached (including `target`).
    pub fn reaching(&self, target: &State) -> BTreeSet<State> {
        let mut reach = BTreeSet::from([target.clone()]);
        loop {
            let before = reach.len();
            for (from, to) in &self.edges {
                if to.keys().any(|t| reach.contains(t)) {
                    reach.insert(from.clone());
                }
            }
            if reach.len() == before {
                return reach;
            }
        }
    }

    fn add(&mut self, from: State, to: State, guard: Option<Guard>) {
        let slot = self
            .edges
            .entry(from)
            .or_default()
            .entry(to)
            .or_insert(guard);
        // One transition, one guard: an unguarded path to the same state wins only if both
        // are unguarded. Keep the stricter (guarded) one when they differ.
        if slot.is_none() {
            *slot = guard;
        }
    }
}

/// The stages a retry policy on `path[i]` covers: from that stage through the first stage
/// that acts irreversibly or takes a person's input (inclusive), or that stage alone when
/// none follows. A failure anywhere in the scope may start the stage again, but only while
/// [`Guard::RetryAllowed`] holds: nothing irreversible journalled, no input consumed (09 §3.5).
pub fn retry_scope<'a>(m: &Manifest, path: &'a [String], i: usize) -> &'a [String] {
    let end = path[i..]
        .iter()
        .position(|s| {
            m.stages
                .get(s)
                .is_some_and(|st| st.has_irreversible_action() || st.human_input.is_some())
        })
        .map_or(i, |j| i + j);
    &path[i..=end]
}

fn applies(own: &Option<Vec<String>>, request_type: &str) -> bool {
    own.as_ref()
        .is_none_or(|l| l.iter().any(|r| r == request_type))
}

/// Generates the transition table of every request type. The manifest must already have
/// passed `rules::validate` (paths resolve).
pub fn generate(m: &Manifest) -> BTreeMap<String, Table> {
    m.request_types
        .iter()
        .map(|(rt_name, rt)| {
            let mut t = Table {
                request_type: rt_name.clone(),
                edges: BTreeMap::new(),
            };
            let path: Vec<&str> = rt.path.iter().map(String::as_str).collect();
            let last_producer = path.iter().rposition(|s| {
                m.artifacts
                    .values()
                    .any(|a| a.produced_by == *s && applies(&a.request_types, rt_name))
            });

            t.add(State::Created, State::Running(path[0].into()), None);
            for (i, &s) in path.iter().enumerate() {
                let Some(stage) = m.stages.get(s) else {
                    continue;
                };
                let running = State::Running(s.into());
                let after = if Some(i) == last_producer {
                    t.add(running.clone(), State::ValidatedUndelivered, None);
                    State::ValidatedUndelivered
                } else {
                    running.clone()
                };
                let next = match path.get(i + 1) {
                    Some(n) => State::Running((*n).into()),
                    None => {
                        debug_assert!(stage.next.iter().any(|n| n == COMPLETE));
                        State::Delivering
                    }
                };
                // A hold plan is armed per launch; without one the run goes straight on.
                t.add(after.clone(), next.clone(), None);
                if let Some(h) = &stage.hold_point {
                    let held = State::Held(h.clone());
                    t.add(after.clone(), held.clone(), None);
                    t.add(held.clone(), next.clone(), None);
                    t.add(
                        held.clone(),
                        State::HeldAborted,
                        Some(Guard::NothingDelivered),
                    );
                    t.add(held, State::HeldTimeout, Some(Guard::NothingDelivered));
                }
                if stage.human_input.is_some() {
                    let waiting = State::WaitingInput(s.into());
                    t.add(running.clone(), waiting.clone(), None);
                    t.add(waiting, running.clone(), None);
                }
                if stage.retry.as_ref().is_some_and(|r| r.max_attempts > 1) {
                    for scoped in retry_scope(m, &rt.path, i) {
                        let again = Some(Guard::RetryAllowed);
                        t.add(State::Running(scoped.clone()), running.clone(), again);
                        if m.stages
                            .get(scoped)
                            .is_some_and(|s| s.human_input.is_some())
                        {
                            t.add(State::WaitingInput(scoped.clone()), running.clone(), again);
                        }
                    }
                }
                // Resume continues after a resumable checkpoint.
                let resumable = stage
                    .checkpoint
                    .as_ref()
                    .and_then(|c| c.resumable)
                    .is_some_and(|r| r != Resumable::Never);
                if resumable && let State::Running(_) = next {
                    t.add(
                        State::Resuming,
                        next.clone(),
                        Some(Guard::CheckpointResumable),
                    );
                }
            }
            t.add(
                State::Delivering,
                State::Complete,
                Some(Guard::ReceiptsAndCleanup),
            );

            let review = State::AgentReviewRequired;
            for to in [
                State::Resuming,
                State::Parked,
                State::Closed,
                State::Cleared,
            ] {
                t.add(review.clone(), to, None);
            }
            t.add(State::Resuming, State::Delivering, None);
            t.add(
                State::Resuming,
                State::Complete,
                Some(Guard::ReceiptsAndCleanup),
            );
            t.add(State::Resuming, State::Parked, None);
            t.add(State::Parked, State::Resuming, None);

            // Universal exits and the kill switch, over every non-terminal state.
            let states = t.states();
            for s in states.iter().filter(|s| !s.is_terminal()) {
                if *s != review {
                    t.add(s.clone(), review.clone(), None);
                    t.add(s.clone(), State::EndedExternal("*".into()), None);
                    t.add(s.clone(), State::Cleared, None);
                }
                let killable = matches!(
                    s,
                    State::Created
                        | State::Running(_)
                        | State::WaitingInput(_)
                        | State::Held(_)
                        | State::ValidatedUndelivered
                        | State::Resuming
                );
                if killable {
                    t.add(s.clone(), State::Disabled, None);
                }
            }
            (rt_name.clone(), t)
        })
        .collect()
}

#[derive(Serialize)]
struct PublishedEdge<'a> {
    from: &'a State,
    to: &'a State,
    #[serde(skip_serializing_if = "Option::is_none")]
    guard: Option<Guard>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Published<'a> {
    task_id: &'a str,
    task_version: &'a str,
    terminal: Vec<String>,
    request_types: BTreeMap<&'a str, Vec<PublishedEdge<'a>>>,
}

/// The transitions of a store that records only some run states (Phase 2b: a job row's
/// `run_state`). A step from `a` to `b`, both recorded, is allowed when the table has a path
/// `a → … → b` whose states in between were not recorded because nothing waits in them:
/// states the store never holds, or a stage on the way (a worker's result can arrive before
/// its start was seen). Every step but the last is unguarded; the last keeps its guard. A
/// person's input, a hold, review, resuming and terminal states are never passed unrecorded.
/// When several paths lead to the same step, an unguarded one makes the step unguarded.
pub fn project(
    table: &Table,
    recorded: &BTreeSet<State>,
) -> BTreeMap<(State, State), Option<Guard>> {
    let passable = |s: &State| -> bool {
        !s.is_terminal()
            && match s {
                State::WaitingInput(_)
                | State::Held(_)
                | State::AgentReviewRequired
                | State::Resuming => false,
                State::Running(_) => true,
                other => !recorded.contains(other),
            }
    };
    let mut out: BTreeMap<(State, State), Option<Guard>> = BTreeMap::new();
    for from in recorded {
        let mut frontier = vec![from.clone()];
        let mut expanded = BTreeSet::new();
        while let Some(at) = frontier.pop() {
            if !expanded.insert(at.clone()) {
                continue;
            }
            let Some(edges) = table.edges.get(&at) else {
                continue;
            };
            for (to, guard) in edges {
                if to == from {
                    continue;
                }
                if recorded.contains(to) {
                    let key = (from.clone(), to.clone());
                    let slot = out.entry(key).or_insert(*guard);
                    // `None` (unguarded) orders before any guard.
                    *slot = (*slot).min(*guard);
                }
                if guard.is_none() && passable(to) {
                    frontier.push(to.clone());
                }
            }
        }
    }
    out
}

/// The generated table as published with the build: sorted, one edge per line.
pub fn publish(m: &Manifest, tables: &BTreeMap<String, Table>) -> String {
    let terminal = [
        State::Complete,
        State::Parked,
        State::Closed,
        State::HeldAborted,
        State::HeldTimeout,
        State::EndedExternal("*".into()),
        State::Cleared,
        State::Disabled,
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    let request_types = tables
        .iter()
        .map(|(name, t)| {
            let edges = t
                .edges
                .iter()
                .flat_map(|(from, to)| {
                    to.iter().map(move |(to, guard)| PublishedEdge {
                        from,
                        to,
                        guard: *guard,
                    })
                })
                .collect();
            (name.as_str(), edges)
        })
        .collect();
    let doc = Published {
        task_id: &m.id,
        task_version: &m.version,
        terminal,
        request_types,
    };
    // One edge per line keeps review diffs readable.
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str(&format!(
        "  \"taskId\": {},\n",
        serde_json::to_string(doc.task_id).unwrap_or_default()
    ));
    out.push_str(&format!(
        "  \"taskVersion\": {},\n",
        serde_json::to_string(doc.task_version).unwrap_or_default()
    ));
    out.push_str(&format!(
        "  \"terminal\": {},\n",
        serde_json::to_string(&doc.terminal).unwrap_or_default()
    ));
    out.push_str("  \"requestTypes\": {");
    let mut first_rt = true;
    for (name, edges) in &doc.request_types {
        out.push_str(if first_rt { "\n" } else { ",\n" });
        first_rt = false;
        out.push_str(&format!(
            "    {}: [\n",
            serde_json::to_string(name).unwrap_or_default()
        ));
        let lines: Vec<String> = edges
            .iter()
            .map(|e| format!("      {}", serde_json::to_string(e).unwrap_or_default()))
            .collect();
        out.push_str(&lines.join(",\n"));
        out.push_str("\n    ]");
    }
    out.push_str("\n  }\n}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_round_trip() {
        for s in [
            "created",
            "running:lookup",
            "waiting_input:lookup",
            "held:before_delivery",
            "validated_undelivered",
            "delivering",
            "agent_review_required",
            "resuming",
            "complete",
            "parked",
            "closed",
            "held_aborted",
            "held_timeout",
            "ended_external:SESSION_EXPIRED",
            "ended_external:*",
            "cleared",
            "disabled",
        ] {
            let state: State = s.parse().unwrap();
            assert_eq!(state.to_string(), s);
        }
        for bad in ["running:", "ended_external:lower", "lookup", "done", "held"] {
            assert!(bad.parse::<State>().is_err(), "{bad}");
        }
    }
}
