#![forbid(unsafe_code)]

pub mod anchors;
pub mod builders;
pub(crate) mod chaos;
mod coverage;
pub mod deadline;
pub mod fakes;
pub mod gates;
pub mod inputs;
pub mod mutants;
mod promise_pool;
pub mod promises;
mod recording;
pub mod recovery;
pub mod render;
pub mod runner;
pub mod service_tests;
pub mod statechart;

#[cfg(test)]
mod tests;

pub use anchors::{check_anchors, program_has_anchors, service_function};
pub use deadline::{ClockMode, Deadline, DeadlineState, set_thread_clock_mode};
pub use gates::{
    gate_limit, gate_start_failed, list_gates, list_gates_filtered, render_gates_summary, run_gates,
};
pub use recording::TestRecording;
pub use render::{
    ChaosReceiptStats, GATE_KILL_KINDS, GATE_KILL_NAMES, KindCounts, MutantTotals, Observation,
    ObservationKind, ProgramReceiptIntegrity, PromiseResultReport, ReceiptMetrics, RecoveryReport,
    SimReceiptStats, TestOutcome, TestResult, TestTotals, UNICODE16_METRICS, VacuityKind,
    compute_program_sha256, detect_terminal_encoding, is_black_box_source,
    render_test_receipt_json, render_test_receipt_text, render_test_result, runtime_span,
    write_test_item, write_test_result,
};
pub use runner::{
    CheckOutcome, GatedCheck, GatedRun, TestConfig, TestSelection, append_function_name,
    instantiate_tests, run_gated, run_tests, select_tests, test_report_error,
};
