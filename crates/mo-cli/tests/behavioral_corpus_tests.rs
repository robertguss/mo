#![forbid(unsafe_code)]
#![cfg(unix)]

use std::io;
use std::path::Path;
use std::process::Command;

fn check_driver(name: &str, args: &[&str]) -> io::Result<()> {
    let script = format!("ci/{name}.py");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let result = Command::new("python3")
        .arg(root.join("ci/run_test_driver.py"))
        .args(["python3", &script, env!("CARGO_BIN_EXE_mo")])
        .args(args)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()?;
    assert!(
        result.status.success(),
        "{script} {args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn programs_obey_the_golden_corpus() -> io::Result<()> {
    for name in ["check_golden", "check_reference_examples", "check_programs"] {
        check_driver(name, &[])?;
    }
    check_driver("check_cli", &["--case", "guide_claims"])
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn durable_state_can_be_inspected_and_upgraded() -> io::Result<()> {
    for name in [
        "check_offline",
        "check_operator",
        "check_upgrades",
        "check_upgrade_fallback",
        "check_upgrade_context",
        "check_upgrade_adoption",
    ] {
        check_driver(name, &[])?;
    }
    Ok(())
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn durable_services_handle_simulation_task_queue_and_cli_controls() -> io::Result<()> {
    for name in ["check_simulation", "check_task_queue"] {
        check_driver(name, &[])?;
    }
    for case in ["service_commands", "service_refusals", "serve_command"] {
        check_driver("check_cli", &["--case", case])?;
    }
    Ok(())
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn codecs_match_the_independent_reference() -> io::Result<()> {
    check_driver("check_crypto", &[])
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn live_services_preserve_state_across_transport_and_upgrade_boundaries() -> io::Result<()> {
    for name in [
        "check_fetch",
        "check_export",
        "check_upgrade_live",
        "check_upgrade_remote",
        "check_network",
    ] {
        check_driver(name, &[])?;
    }
    Ok(())
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn invalid_programs_report_the_documented_diagnostics() -> io::Result<()> {
    check_driver("check_errors", &[])?;
    check_driver("check_cli", &["--case", "diagnostic_goldens_and_arguments"])
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn declared_capabilities_constrain_files_processes_and_network_streams() -> io::Result<()> {
    for case in [
        "file_tree_confinement",
        "command_binary_stdin",
        "binary_console_and_env_trace",
        "outbound_stream_confinement",
        "outbound_websocket",
        "structured_tasks",
    ] {
        check_driver("check_cli", &["--case", case])?;
    }
    Ok(())
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn promises_generate_and_shrink_generic_and_related_inputs() -> io::Result<()> {
    for case in [
        "scalar_promises",
        "promise_boundaries",
        "generic_promises",
        "collection_promises",
        "fake_capability_promises",
        "composite_promises",
        "composite_deadlines",
        "hidden_promises",
        "promise_shrinking",
        "strength_checks",
        "promise_selection",
        "recovery_checks",
        "service_promise_checks",
    ] {
        check_driver("check_cli", &["--case", case])?;
    }
    Ok(())
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn source_commands_preserve_identity_and_behavior_across_modules() -> io::Result<()> {
    for case in [
        "diff_command",
        "diff_public_surface",
        "fix_bridges",
        "fix_command",
        "lower_source_fixtures",
        "captures",
        "anchors",
        "generic_imports",
        "imported_constants",
        "filenames",
        "observations",
    ] {
        check_driver("check_cli", &["--case", case])?;
    }
    Ok(())
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn runner_and_bundle_report_selection_and_source_coverage() -> io::Result<()> {
    for case in [
        "runner",
        "emit_command",
        "build_and_coverage",
        "install_command",
    ] {
        check_driver("check_cli", &["--case", case])?;
    }
    Ok(())
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn standard_library_and_packages_pass_their_contracts() -> io::Result<()> {
    check_driver("check_lib", &["--seconds", "12"])
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn formatting_preserves_diagnostics_and_execution_of_the_fixture_corpus() -> io::Result<()> {
    check_driver("check_format", &["--fixture-corpus"])
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn unicode_operations_match_the_pinned_reference_tables() -> io::Result<()> {
    check_driver("check_unicode16", &["--mo-cli"])
}
