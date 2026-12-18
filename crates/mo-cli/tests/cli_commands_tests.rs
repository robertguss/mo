#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn temp_dir(tag: &str) -> PathBuf {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mo-cli-cmd-{tag}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        std::fs::create_dir_all(&dir).is_ok(),
        "create temp dir {}",
        dir.display()
    );
    dir
}

#[test]
fn cli_install_creates_launcher_and_rejects_traversal_name() {
    let dir = temp_dir("install");
    let prog = dir.join("main.mo");
    std::fs::write(
        &prog,
        "module Main\n\nfn main(console: Console) : Unit\n  console.print(\"installed-ok\")\nend\n",
    )
    .expect("write main.mo");

    let bin_dir = dir.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("mkdir bin");
    let install_ok = Command::new(mo_bin())
        .args([
            "install",
            "--bin-dir",
            &bin_dir.display().to_string(),
            "--name",
            "demo-tool",
            &prog.display().to_string(),
        ])
        .output()
        .expect("mo install");
    assert!(
        install_ok.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&install_ok.stderr)
    );
    let installed_bin = bin_dir.join("demo-tool");
    assert!(installed_bin.exists(), "installed launcher missing");

    let run_installed = Command::new(&installed_bin)
        .output()
        .expect("run installed launcher");
    assert!(
        run_installed.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&run_installed.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_installed.stdout).trim(),
        "installed-ok"
    );

    let install_bad_name = Command::new(mo_bin())
        .args([
            "install",
            "--bin-dir",
            &bin_dir.display().to_string(),
            "--name",
            "../escape",
            &prog.display().to_string(),
        ])
        .output()
        .expect("mo install bad name");
    assert!(!install_bad_name.status.success());
    let bad_err = String::from_utf8_lossy(&install_bad_name.stderr);
    assert!(!bad_err.is_empty(), "expected error on traversal name");
    assert!(!dir.join("escape").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_doc_renders_module_json_and_function_signature() {
    let doc_out = Command::new(mo_bin())
        .args(["doc", "Text", "--json"])
        .output()
        .expect("mo doc Text --json");
    assert!(
        doc_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&doc_out.stderr)
    );
    let json = String::from_utf8_lossy(&doc_out.stdout);
    assert!(
        json.contains("\"query\":\"Text\"") && json.contains("\"Text.contains?\""),
        "{json}"
    );

    let doc_fn = Command::new(mo_bin())
        .args(["doc", "Text.split"])
        .output()
        .expect("mo doc Text.split");
    assert!(
        doc_fn.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&doc_fn.stderr)
    );
    let fn_out = String::from_utf8_lossy(&doc_fn.stdout);
    assert!(
        fn_out.contains("split") && fn_out.contains("Text"),
        "{fn_out}"
    );
}

#[test]
fn cli_check_json_reports_dispatch_and_durable_actor_fix_diagnostics() {
    let dir = temp_dir("check-json");
    let dispatch_bad = dir.join("dispatch-bad.mo");
    std::fs::write(
        &dispatch_bad,
        r#"module DispatchBad

struct BoxA
  n: Int
end

fn only_a(x: BoxA, k: Int) : Int
  x.n + k
end

fn main() : Int
  b = BoxA(n: 1)
  _ = b.nonexistent_method(1)
  _ = b.only_a()
  _ = b.only_a(1, 2)
  _ = 123.only_a(1)
  0
end
"#,
    )
    .expect("write dispatch-bad.mo");
    let check_dispatch = Command::new(mo_bin())
        .args(["check", "--json", &dispatch_bad.display().to_string()])
        .output()
        .expect("check dispatch errors");
    assert_eq!(check_dispatch.status.code(), Some(1));
    let dispatch_json = String::from_utf8_lossy(&check_dispatch.stdout);
    assert!(
        dispatch_json.contains("\"record\":\"diagnostic\""),
        "{dispatch_json}"
    );
    assert!(
        dispatch_json.contains("\"code\":\"E0065\"")
            && dispatch_json.contains("the record has no such field"),
        "{dispatch_json}"
    );

    let svc_fix_file = dir.join("svc-fix.mo");
    std::fs::write(
        &svc_fix_file,
        r#"module SvcFix

struct State
  count: Int
end

durable actor Counter
  state State = State(count: 0)
  calls bump
end

fn bump(s: State, _now: Time) : State
  State(count: s.count + 1)
end

init = 1

fn helper(s: State, now: Time) : State
  bump(s, now)
end

test "calls bump"
  _ = init
  t = Time.from_unix_seconds(0) or stop "t"
  assert bump(State(count: 0), t).count == 1
end
"#,
    )
    .expect("write svc-fix.mo");
    let svc_check = Command::new(mo_bin())
        .args(["check", "--json", &svc_fix_file.display().to_string()])
        .output()
        .expect("check bare-state read-only actor call");
    assert_eq!(svc_check.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&svc_check.stdout).contains("\"errors\":0"),
        "{}",
        String::from_utf8_lossy(&svc_check.stdout)
    );
    let svc_test = Command::new(mo_bin())
        .args(["test", &svc_fix_file.display().to_string()])
        .output()
        .expect("test bare-state read-only actor call");
    assert_eq!(
        svc_test.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&svc_test.stdout),
        String::from_utf8_lossy(&svc_test.stderr)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_test_filters_emits_lcov_lists_and_records_rewindable_failure_trace() {
    let dir = temp_dir("test-flags");
    let test_prog = dir.join("filter-tests.mo");
    std::fs::write(
        &test_prog,
        r#"module FilterTests

fn inc(x: Int) : Int
  x + 1
end

test "alpha works"
  assert inc(1) == 2
end

test "beta works"
  assert inc(2) == 3
end
"#,
    )
    .expect("write filter-tests.mo");

    let lcov_file = dir.join("cov.lcov");
    let test_filtered = Command::new(mo_bin())
        .args([
            "test",
            "--only",
            "FilterTests.test.1",
            "--in",
            "FilterTests",
            "--coverage",
            "--lcov",
            &lcov_file.display().to_string(),
            "--json",
            &test_prog.display().to_string(),
        ])
        .output()
        .expect("mo test --only --json");
    assert!(
        test_filtered.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&test_filtered.stdout),
        String::from_utf8_lossy(&test_filtered.stderr)
    );
    let filtered_stdout = String::from_utf8_lossy(&test_filtered.stdout);
    assert!(
        filtered_stdout.contains("FilterTests.test.1"),
        "{filtered_stdout}"
    );
    assert!(
        !filtered_stdout.contains("FilterTests.test.2"),
        "{filtered_stdout}"
    );
    let lcov = std::fs::read_to_string(&lcov_file).expect("read lcov");
    assert!(
        lcov.contains("SF:") && lcov.contains("end_of_record"),
        "unexpected lcov contents: {lcov}"
    );

    let test_listed = Command::new(mo_bin())
        .args(["test", "--list", &test_prog.display().to_string()])
        .output()
        .expect("mo test --list");
    assert!(test_listed.status.success());
    let listed = String::from_utf8_lossy(&test_listed.stdout);
    assert!(
        listed.contains("FilterTests.test.1") && listed.contains("FilterTests.test.2"),
        "{listed}"
    );

    let trace_dir = dir.join("test-traces");
    let failing_test = dir.join("fail-trace.mo");
    std::fs::write(
        &failing_test,
        r#"module FailTrace

fn double(x: Int) : Int
  x * 2
end

test "intentional failure for trace recording"
  v = double(4)
  assert v == 9
end
"#,
    )
    .expect("write fail-trace.mo");
    let rec_test = Command::new(mo_bin())
        .args([
            "test",
            "--record",
            &trace_dir.display().to_string(),
            &failing_test.display().to_string(),
        ])
        .output()
        .expect("mo test --record on failing test");
    assert_eq!(rec_test.status.code(), Some(1));
    let recorded_trace = std::fs::read_dir(&trace_dir)
        .expect("read trace dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "motrace"))
        .expect("recorded test failure .motrace");
    let rewind_test = Command::new(mo_bin())
        .args(["rewind", "--json", &recorded_trace.display().to_string()])
        .output()
        .expect("mo rewind on test failure trace");
    assert!(
        rewind_test.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&rewind_test.stdout),
        String::from_utf8_lossy(&rewind_test.stderr)
    );
    let rewind_stdout = String::from_utf8_lossy(&rewind_test.stdout);
    assert!(
        rewind_stdout.contains("FailTrace") || rewind_stdout.contains("double"),
        "{rewind_stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_run_enforces_max_depth_and_rejects_unknown_engine() {
    let dir = temp_dir("run-flags");
    let depth_prog = dir.join("depth.mo");
    std::fs::write(
        &depth_prog,
        "module Depth\nfn rec(n: Int) : Int\n  if n == 0: 0 else: 1 + rec(n - 1)\nend\nfn main() : Int\n  rec(200)\nend\n",
    )
    .expect("write depth.mo");

    let depth_out = Command::new(mo_bin())
        .args([
            "run",
            "--max-depth",
            "10",
            "--engine",
            "vm",
            &depth_prog.display().to_string(),
        ])
        .output()
        .expect("mo run --max-depth 10");
    assert_eq!(depth_out.status.code(), Some(70));
    let depth_err = String::from_utf8_lossy(&depth_out.stderr);
    assert!(
        depth_err.contains("depth") || depth_err.contains("--max-depth"),
        "{depth_err}"
    );

    let bad_engine = Command::new(mo_bin())
        .args([
            "run",
            "--engine",
            "bogus",
            &depth_prog.display().to_string(),
        ])
        .output()
        .expect("mo run --engine bogus");
    assert_eq!(bad_engine.status.code(), Some(2));
    let engine_err = String::from_utf8_lossy(&bad_engine.stderr);
    assert!(
        engine_err.contains("bogus") || engine_err.contains("--engine"),
        "{engine_err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
