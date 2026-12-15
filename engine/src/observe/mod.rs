//! Telemetry (DAF v3 chapter 13, milestone M0c): what happened in every run, written in the
//! same transaction as each state change (migration 0073's triggers), checked against the
//! registry in `contracts/telemetry/v1`, reduced to a summary per run and queried through
//! bounded presets. `crate::telemetry` is the process log (tracing) and is a different thing.

pub mod brief;
pub mod env;
pub mod ledgers;
pub mod monitor;
pub mod privacy;
pub mod query;
pub mod reducer;
pub mod registry;
pub mod retention;
pub mod verify;
pub mod writer;
