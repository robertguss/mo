#![forbid(unsafe_code)]

pub mod diff;
mod diff_alarms;
pub mod offline;
pub mod offline_output;
pub mod rehearse;
pub mod rewind;
pub mod trace_replay;

pub use diff::{DiffOptions, run_diff};
pub use offline::{QueryOptions, ReplayOptions, run_query, run_replay};
pub use rehearse::{RehearseOptions, run_rehearse};
pub use trace_replay::{TraceReplayOptions, run_trace_replay};
