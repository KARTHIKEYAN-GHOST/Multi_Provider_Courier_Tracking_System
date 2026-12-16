//! The task layer of the Deterministic Automation Framework (DAF v3, milestone M0b).
//!
//! A task is declared once in `task.json` (spec 09 §2). This module reads the manifest,
//! enforces the validation rules beyond the schema (09 §2 rules 1-7, §23 rules 8-16),
//! generates the run-state transition table from the stage graph (09 §3) and the
//! conformance cases (09 §19). A manifest that fails any rule is a `CONFIG_FAULT`: the
//! Engine refuses to start with it.

pub mod conformance;
pub mod courier;
pub mod files;
pub mod general;
pub mod graph;
pub mod ladder;
pub mod load;
pub mod manifest;
pub mod rules;
pub mod schema;
pub mod strict;
pub mod taxonomy;

use std::fmt;

/// One broken rule. `rule` is the number in 09 §2 / §23 (1-16); 0 is the schema itself
/// (a field of the wrong type, a value outside its enum, a missing required field) and the
/// few sanity rules this implementation adds (listed in `docs/task-manifest.md`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Fault {
    pub rule: u8,
    pub at: String,
    pub message: String,
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "rule {} at {}: {}", self.rule, self.at, self.message)
    }
}

/// A manifest that may not run: every fault found, sorted by rule then place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFault {
    pub faults: Vec<Fault>,
}

impl ConfigFault {
    pub const CODE: &'static str = "CONFIG_FAULT";

    pub fn single(rule: u8, at: impl Into<String>, message: impl Into<String>) -> Self {
        ConfigFault {
            faults: vec![Fault {
                rule,
                at: at.into(),
                message: message.into(),
            }],
        }
    }

    /// The rule numbers broken, without repeats, in order.
    pub fn rules(&self) -> Vec<u8> {
        let mut rules: Vec<u8> = self.faults.iter().map(|f| f.rule).collect();
        rules.dedup();
        rules
    }
}

impl fmt::Display for ConfigFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: the task manifest is not valid", Self::CODE)?;
        for fault in &self.faults {
            write!(f, "\n  - {fault}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConfigFault {}
