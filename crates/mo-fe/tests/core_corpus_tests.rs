#![forbid(unsafe_code)]
#![cfg(unix)]

use std::io;
use std::path::Path;
use std::process::Command;

fn check_driver(driver: &str, args: &[&str]) -> io::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let result = Command::new("python3")
        .arg(root.join("ci/run_test_driver.py"))
        .args(["python3", driver])
        .args(args)
        .arg(env!("CARGO_BIN_EXE_mo-fe"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()?;
    assert!(
        result.status.success(),
        "{driver}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn grammar_and_core_corpora_keep_their_expected_verdicts() -> io::Result<()> {
    check_driver(
        "ci/check_rust_frontend.py",
        &["--rust-corpus", "--skip-build", "--jobs", "3", "--mo-fe"],
    )
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn core_compiles_deterministically_and_preserves_big_integer_constants() -> io::Result<()> {
    check_driver("ci/check_codegen.py", &["--mo-fe"])
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn compiled_core_matches_lean_reference_outcomes() -> io::Result<()> {
    check_driver("ci/check_core_differential.py", &["--goldens"])
}

#[test]
#[ignore = "python driver corpus; run via ci/check.sh drivers or -- --include-ignored"]
fn decimal_arithmetic_matches_exact_rational_arithmetic() -> io::Result<()> {
    check_driver("ci/check_vm.py", &["--mo-fe-decimals"])
}
