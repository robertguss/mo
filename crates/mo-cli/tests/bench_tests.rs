#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::Command;

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mo-bench-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[test]
fn bench_refuses_debug_build_and_enforces_min_trials() {
    let dir = temp_dir("guards");
    let file = dir.join("main.mo");
    std::fs::write(
        &file,
        r#"module Main
fn bench_add() : Int
  1 + 2
end
"#,
    )
    .expect("write main.mo");

    if cfg!(debug_assertions) {
        let out = Command::new(mo_bin())
            .args(["bench", &file.display().to_string()])
            .output()
            .expect("run mo bench without --allow-debug");
        assert_eq!(out.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("debug builds"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let low_trials = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "4",
            &file.display().to_string(),
        ])
        .output()
        .expect("run mo bench --trials 4");
    assert_eq!(low_trials.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&low_trials.stderr).contains("at least 5"),
        "{}",
        String::from_utf8_lossy(&low_trials.stderr)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bench_rejects_unit_return_error_return_and_ab_output_mismatch() {
    let dir = temp_dir("rejects");

    let unit_file = dir.join("main.mo");
    std::fs::write(
        &unit_file,
        r#"module Main
fn bench_noop() : Unit
  Unit
end
"#,
    )
    .expect("write unit bench");
    let unit_out = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            &unit_file.display().to_string(),
        ])
        .output()
        .expect("run unit bench");
    assert_eq!(unit_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&unit_out.stderr).contains("returns Unit"),
        "{}",
        String::from_utf8_lossy(&unit_out.stderr)
    );

    let err_dir = dir.join("err_case");
    std::fs::create_dir_all(&err_dir).expect("mkdir");
    let err_file = err_dir.join("main.mo");
    std::fs::write(
        &err_file,
        r#"module Main
fn bench_err() : Result(Int, Text)
  Error("nope")
end
"#,
    )
    .expect("write err bench");
    let err_out = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            &err_file.display().to_string(),
        ])
        .output()
        .expect("run err bench");
    assert_eq!(err_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&err_out.stderr).contains("returned an error"),
        "{}",
        String::from_utf8_lossy(&err_out.stderr)
    );

    let mis_dir = dir.join("mismatch_case");
    std::fs::create_dir_all(&mis_dir).expect("mkdir");
    let mis_file = mis_dir.join("main.mo");
    std::fs::write(
        &mis_file,
        r#"module Main
fn bench_a() : Int
  42
end
fn bench_b() : Int
  43
end
"#,
    )
    .expect("write mismatch bench");
    let mis_out = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            "--compare",
            "bench_a:bench_b",
            &mis_file.display().to_string(),
        ])
        .output()
        .expect("run mismatch bench");
    assert_eq!(mis_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&mis_out.stderr).contains("output mismatch"),
        "{}",
        String::from_utf8_lossy(&mis_out.stderr)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bench_reports_deterministic_counters_rc_reuse_and_ab_verdicts() {
    let dir = temp_dir("counters-ab");
    let file = dir.join("main.mo");
    std::fs::write(
        &file,
        r#"module Main

struct Acc
  sum: Int
  step: Int
end

fn bump(acc: Acc, n: Int) : Acc
  case acc
    Acc(sum: s, step: st): Acc(sum: s + n, step: st + 1)
  end
end

fn bench_reuse() : Int
  var acc = Acc(sum: 0, step: 0)
  for i in 0..200
    acc = bump(acc, i)
  end
  acc.sum
end

fn bench_same_a() : Int
  var total = 0
  for i in 0..100
    total += i
  end
  total
end

fn bench_same_b() : Int
  var total = 0
  for i in 0..100
    total += i
  end
  total
end

fn bench_slow() : Int
  var total = 0
  for _ in 0..4000
    var inner = 0
    for i in 0..10
      inner += i
    end
    total = inner
  end
  total
end

fn bench_fast() : Int
  var total = 0
  for i in 0..10
    total += i
  end
  total
end
"#,
    )
    .expect("write main.mo");

    let run1 = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            "--warmup",
            "1",
            "--json",
            &file.display().to_string(),
        ])
        .output()
        .expect("run single bench #1");
    assert!(
        run1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&run1.stderr)
    );
    let out1 = String::from_utf8_lossy(&run1.stdout);
    let reuse_line = out1
        .lines()
        .find(|l| l.contains("\"name\":\"bench_reuse\""))
        .expect("bench_reuse JSON line");
    assert!(reuse_line.contains("\"output\":\"19900\""), "{reuse_line}");
    assert!(
        !reuse_line.contains("\"vm_instructions\":0"),
        "{reuse_line}"
    );
    assert!(
        !reuse_line.contains("\"rc_reuse_hits\":0"),
        "expected Perceus RC reuse hits > 0: {reuse_line}"
    );

    let cmp_fast = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            "--warmup",
            "1",
            "--compare",
            "bench_slow:bench_fast",
            "--json",
            &file.display().to_string(),
        ])
        .output()
        .expect("run compare slow vs fast");
    assert!(
        cmp_fast.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cmp_fast.stderr)
    );
    let fast_out = String::from_utf8_lossy(&cmp_fast.stdout);
    assert!(fast_out.contains("\"verdict\":\"faster\""), "{fast_out}");

    let cmp_same = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "7",
            "--warmup",
            "2",
            "--compare",
            "bench_same_a:bench_same_b",
            &file.display().to_string(),
        ])
        .output()
        .expect("run compare same vs same");
    assert!(cmp_same.status.success());
    let same_out = String::from_utf8_lossy(&cmp_same.stdout);
    assert!(
        same_out.contains("inconclusive (overlapping ranges)"),
        "{same_out}"
    );
    if cfg!(debug_assertions) {
        assert!(same_out.contains("[WARNING: debug build]"), "{same_out}");
    }

    let run2 = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            "--warmup",
            "1",
            "--json",
            &file.display().to_string(),
        ])
        .output()
        .expect("run single bench #2");
    assert!(run2.status.success());
    let out2 = String::from_utf8_lossy(&run2.stdout);
    let reuse_line2 = out2
        .lines()
        .find(|l| l.contains("\"name\":\"bench_reuse\""))
        .expect("bench_reuse JSON line #2");
    let expected_debug = format!("\"debug_build\":{}", cfg!(debug_assertions));
    assert!(reuse_line.contains(&expected_debug), "{reuse_line}");
    let extract = |line: &str, key: &str| -> u64 {
        let pat = format!("\"{key}\":");
        let rest = line.split_once(&pat).expect("key").1;
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse().expect("u64")
    };
    for key in [
        "vm_instructions",
        "heap_allocs",
        "heap_peak_bytes",
        "rc_reuse_hits",
        "rc_reuse_misses",
    ] {
        assert_eq!(
            extract(reuse_line, key),
            extract(reuse_line2, key),
            "deterministic counter mismatch for {key}"
        );
    }
    assert!(extract(reuse_line, "heap_allocs") > 0);
    assert!(extract(reuse_line, "heap_peak_bytes") > 0);

    let cmp_slow = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            "--warmup",
            "1",
            "--compare",
            "bench_fast:bench_slow",
            "--json",
            &file.display().to_string(),
        ])
        .output()
        .expect("run compare fast vs slow");
    assert!(cmp_slow.status.success());
    let slow_out = String::from_utf8_lossy(&cmp_slow.stdout);
    assert!(slow_out.contains("\"verdict\":\"slower\""), "{slow_out}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bench_canonical_ab_equality_user_enum_discovery_and_two_file_validation() {
    let dir = temp_dir("canonical");
    let v1 = dir.join("v1.mo");
    let v2 = dir.join("v2.mo");
    let v2_mismatch = dir.join("v2-mismatch.mo");
    let special = dir.join("special.mo");
    let generic_file = dir.join("generic.mo");

    std::fs::write(
        &v1,
        r#"module V1

struct Point
  x: Int
  y: Int
end

fn bench_point() : Point
  Point(x: 3, y: 4)
end

fn bench_map() : Map(Text, Int)
  {"a": 1, "b": 2}
end

fn bench_zero() : Float
  0.0
end
"#,
    )
    .expect("write v1.mo");

    std::fs::write(
        &v2,
        r#"module V2

struct Point
  x: Int
  y: Int
end

fn bench_point() : Point
  Point(x: 3, y: 4)
end

fn bench_map() : Map(Text, Int)
  {"b": 2, "a": 1}
end

fn bench_zero() : Float
  -0.0
end
"#,
    )
    .expect("write v2.mo");

    let two_file_ok = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            "--warmup",
            "0",
            "--json",
            &v1.display().to_string(),
            &v2.display().to_string(),
        ])
        .output()
        .expect("run two-file canonical A/B");
    assert!(
        two_file_ok.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&two_file_ok.stdout),
        String::from_utf8_lossy(&two_file_ok.stderr)
    );
    let two_out = String::from_utf8_lossy(&two_file_ok.stdout);
    assert!(two_out.contains("\"name\":\"bench_point\""), "{two_out}");
    assert!(two_out.contains("\"name\":\"bench_map\""), "{two_out}");
    assert!(two_out.contains("\"name\":\"bench_zero\""), "{two_out}");

    std::fs::write(
        &v2_mismatch,
        r#"module V2Mismatch

fn bench_point() : Int
  1
end
"#,
    )
    .expect("write v2_mismatch.mo");

    let mismatched_sets = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            "--warmup",
            "0",
            &v1.display().to_string(),
            &v2_mismatch.display().to_string(),
        ])
        .output()
        .expect("run mismatched bench sets");
    assert_eq!(mismatched_sets.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&mismatched_sets.stderr).contains("benchmark sets differ"),
        "{}",
        String::from_utf8_lossy(&mismatched_sets.stderr)
    );

    std::fs::write(
        &special,
        r#"module Special

enum Status
  Good
  Bad
end

struct Helper
  n: Int
end

fn bench_step(self: Helper) : Int
  self.n + 1
end

fn bench_user_enum() : Status
  Bad
end

fn bench_list_cow() : Int
  var xs = [1, 2, 3]
  for i in 0..40
    xs = xs.append(i)
  end
  shared = xs
  _ = xs.append(99)
  shared.size
end

fn bench_nan_a() : Float
  0.0 / 0.0
end

fn bench_nan_b() : Float
  0.0 / 0.0
end
"#,
    )
    .expect("write special.mo");

    let special_ok = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            "--warmup",
            "0",
            "--json",
            "--compare",
            "bench_user_enum:bench_user_enum",
            &special.display().to_string(),
        ])
        .output()
        .expect("user enum named Status.Error should not be treated as Result.Error");
    assert!(
        special_ok.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&special_ok.stdout),
        String::from_utf8_lossy(&special_ok.stderr)
    );

    let list_cow = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            "--warmup",
            "0",
            "--json",
            "--compare",
            "bench_list_cow:bench_list_cow",
            &special.display().to_string(),
        ])
        .output()
        .expect("list cow reuse counters");
    assert!(list_cow.status.success());
    let list_out = String::from_utf8_lossy(&list_cow.stdout);
    assert!(!list_out.contains("\"rc_reuse_hits\":0"), "{list_out}");
    assert!(!list_out.contains("\"rc_reuse_misses\":0"), "{list_out}");
    assert!(!list_out.contains("\"heap_allocs\":0"), "{list_out}");

    let nan_cmp = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            "--warmup",
            "0",
            "--compare",
            "bench_nan_a:bench_nan_b",
            &special.display().to_string(),
        ])
        .output()
        .expect("NaN vs NaN must mismatch");
    assert_eq!(nan_cmp.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&nan_cmp.stderr).contains("A/B output mismatch"),
        "{}",
        String::from_utf8_lossy(&nan_cmp.stderr)
    );

    std::fs::write(
        &generic_file,
        r#"module Generic

fn bench_id(x: T) : T
  x
end
"#,
    )
    .expect("write generic.mo");

    let gen_out = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            "--warmup",
            "0",
            "--json",
            &generic_file.display().to_string(),
        ])
        .output()
        .expect("generic bench rejected");
    assert_eq!(gen_out.status.code(), Some(1));
    let gen_stdout = String::from_utf8_lossy(&gen_out.stdout);
    assert!(
        gen_stdout.contains("\"record\":\"version\""),
        "{gen_stdout}"
    );
    assert!(gen_stdout.contains("cannot be generic"), "{gen_stdout}");

    let bad_cmp = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--compare",
            "no_colon",
            &dir.join("does_not_exist.mo").display().to_string(),
        ])
        .output()
        .expect("bad --compare exits 2 before compiling");
    assert_eq!(bad_cmp.status.code(), Some(2));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn format_cli_covers_file_stdin_and_error_paths() {
    use std::io::Write;
    use std::process::Stdio;

    let dir = temp_dir("fmt-cli");
    let dirty = dir.join("dirty.mo");
    let invalid = dir.join("invalid.mo");
    let raw = "module Dirty\nfn f( ) : Int\n 1\nend\n";
    let expected = "module Dirty\nfn f() : Int\n  1\nend\n";
    std::fs::write(&dirty, raw).expect("write dirty");
    std::fs::write(&invalid, "module Invalid\nfn\n").expect("write invalid");

    let mut child = Command::new(mo_bin())
        .args(["format", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn format --stdin");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(raw.as_bytes())
        .expect("write stdin");
    let stdin_out = child.wait_with_output().expect("wait format --stdin");
    assert!(stdin_out.status.success());
    assert_eq!(String::from_utf8_lossy(&stdin_out.stdout), expected);

    let mut bad_child = Command::new(mo_bin())
        .args(["format", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn format --stdin invalid");
    bad_child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(b"module Bad\nfn\n")
        .expect("write bad stdin");
    let bad_stdin_out = bad_child.wait_with_output().expect("wait bad stdin");
    assert_eq!(bad_stdin_out.status.code(), Some(1));

    let fmt_check_dirty = Command::new(mo_bin())
        .args(["format", "--check", &dirty.display().to_string()])
        .output()
        .expect("format --check dirty");
    assert_eq!(fmt_check_dirty.status.code(), Some(1));
    assert!(fmt_check_dirty.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&fmt_check_dirty.stderr).contains(&dirty.display().to_string()),
        "{}",
        String::from_utf8_lossy(&fmt_check_dirty.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&dirty).expect("dirty file must remain untouched"),
        raw
    );

    let mut check_stdin = Command::new(mo_bin())
        .args(["format", "--stdin", "--check"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn format --stdin --check");
    check_stdin
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(raw.as_bytes())
        .expect("write stdin");
    let check_stdin_out = check_stdin
        .wait_with_output()
        .expect("wait format --stdin --check");
    assert_eq!(check_stdin_out.status.code(), Some(1));
    assert!(check_stdin_out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&check_stdin_out.stderr),
        "<stdin>\n"
    );

    let fmt_write = Command::new(mo_bin())
        .args(["format", &dirty.display().to_string()])
        .output()
        .expect("format write");
    assert!(fmt_write.status.success());
    assert_eq!(
        std::fs::read_to_string(&dirty).expect("read formatted"),
        expected
    );

    let fmt_check_clean = Command::new(mo_bin())
        .args(["format", "--check", &dirty.display().to_string()])
        .output()
        .expect("format --check clean");
    assert_eq!(fmt_check_clean.status.code(), Some(0));
    assert!(fmt_check_clean.stdout.is_empty());
    assert!(fmt_check_clean.stderr.is_empty());

    let fmt_err = Command::new(mo_bin())
        .args(["format", &invalid.display().to_string()])
        .output()
        .expect("format invalid");
    assert_eq!(fmt_err.status.code(), Some(1));

    let fmt_dir = Command::new(mo_bin())
        .args(["format", &dir.display().to_string()])
        .output()
        .expect("format directory");
    assert_eq!(fmt_dir.status.code(), Some(1));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bench_vm_json_and_error_paths() {
    let dir = temp_dir("bench-vm-json");
    let prog = dir.join("main.mo");
    std::fs::write(
        &prog,
        r#"module Main

fn bench_work() : Int
  var s = 0
  for i in 0..50
    s += i
  end
  s
end
"#,
    )
    .expect("write main.mo");

    let bench_vm_json = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            "--warmup",
            "1",
            "--engine",
            "vm",
            "--json",
            &prog.display().to_string(),
        ])
        .output()
        .expect("bench --engine vm --json");
    assert!(
        bench_vm_json.status.success(),
        "{}",
        String::from_utf8_lossy(&bench_vm_json.stderr)
    );
    assert!(
        String::from_utf8_lossy(&bench_vm_json.stdout).contains("\"name\":\"bench_work\""),
        "{}",
        String::from_utf8_lossy(&bench_vm_json.stdout)
    );

    let bench_missing_cmp = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            "--compare",
            "bench_work:no_such_fn",
            "--json",
            &prog.display().to_string(),
        ])
        .output()
        .expect("bench missing compare fn");
    assert_eq!(bench_missing_cmp.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&bench_missing_cmp.stdout).contains("\"record\":\"error\""),
        "{}",
        String::from_utf8_lossy(&bench_missing_cmp.stdout)
    );

    let bench_syntax = dir.join("broken.mo");
    std::fs::write(&bench_syntax, "module Broken\nfn\n").expect("write broken");
    let bench_err_json = Command::new(mo_bin())
        .args([
            "bench",
            "--allow-debug",
            "--trials",
            "5",
            "--json",
            &bench_syntax.display().to_string(),
        ])
        .output()
        .expect("bench broken json");
    assert_eq!(bench_err_json.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&bench_err_json.stdout).contains("\"record\":\"version\""),
        "{}",
        String::from_utf8_lossy(&bench_err_json.stdout)
    );

    let _ = std::fs::remove_dir_all(&dir);
}
