#![forbid(unsafe_code)]

mod analysis;
pub mod anchors;
pub mod bench_cmd;
pub mod build_cmd;
pub mod cli;
pub mod deps_cmd;
mod doc;
pub mod execute;
pub mod fix;
pub mod format;
pub mod fs_util;
mod ide;
pub mod identity;
pub mod index;
pub mod install;
mod jsonrpc;
pub mod kit_cmd;
pub mod lsp_cmd;
pub mod mcp_cmd;
pub mod recipe_cmd;
pub mod render;
mod reuse;
pub mod rewind_cmd;
pub mod run;
pub mod sandbox_exec;
pub mod test_cmd;
pub mod watch_run;

#[cfg(test)]
mod tests;

pub use analysis::{Analysis, WorkspaceCache};
pub use cli::{
    BenchOpts, Cli, CliParseError, Command, EmitKind, KitOpts, RewindOpts, SandboxOpts, ServeOpts,
    StatechartOpts, TestOpts, UpgradeOpts, format_help, parse_cli, parse_cli_os,
    valid_install_name,
};
pub use execute::{execute_cli, resolve_library_dir};
pub use identity::{
    DEFAULT_BUILD_LIBRARY_ROOT, IdentityError, MO_EMBEDDED_GUIDE, MO_EMBEDDED_REFERENCE,
    MO_VERSION, MO_VERSION_LINE, default_library_root, executable_path, runtime_identity_digest,
    runtime_identity_hex, version, version_line,
};
pub use render::{
    Observation, ObservationKind, TestOutcome, TestResult, TestTotals, UNICODE16_METRICS,
    detect_terminal_encoding, render_test_result, runtime_span, write_defect, write_diagnostics,
    write_test_item, write_test_result, write_version,
};
