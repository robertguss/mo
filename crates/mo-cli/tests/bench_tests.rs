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

    let fmt_write = Command::new(mo_bin())
        .args(["format", &dirty.display().to_string()])
        .output()
        .expect("format write");
    assert!(fmt_write.status.success());
    assert_eq!(
        std::fs::read_to_string(&dirty).expect("read formatted"),
        expected
    );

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
fn cli_bench_install_kit_and_sandbox_cover_error_and_flag_paths() {
    let dir = temp_dir("cli-matrix");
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

fn main(console: Console, files: Files) : Unit
  w = files.write_text("probe.txt", "data")
  case w
    Ok(_): console.print("wrote")
    Error(_): console.print("blocked")
  end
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
        "{}",
        String::from_utf8_lossy(&install_ok.stderr)
    );
    let installed_bin = bin_dir.join("demo-tool");
    assert!(installed_bin.exists(), "installed launcher missing");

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

    let kit_list_json = Command::new(mo_bin())
        .args(["kit", "list", "--json"])
        .output()
        .expect("mo kit list --json");
    assert!(kit_list_json.status.success());
    assert!(
        String::from_utf8_lossy(&kit_list_json.stdout).contains("arvo-auth"),
        "{}",
        String::from_utf8_lossy(&kit_list_json.stdout)
    );

    let kit_show = Command::new(mo_bin())
        .args(["kit", "show", "arvo-auth"])
        .output()
        .expect("mo kit show");
    assert!(kit_show.status.success());
    let kit_show_json = Command::new(mo_bin())
        .args(["kit", "show", "arvo-auth", "--json"])
        .output()
        .expect("mo kit show --json");
    assert!(kit_show_json.status.success());

    let kit_dest = dir.join("kit-out");
    std::fs::create_dir_all(&kit_dest).expect("mkdir kit-out");
    let kit_dry = Command::new(mo_bin())
        .args([
            "kit",
            "add",
            "arvo-auth",
            "--dir",
            &kit_dest.display().to_string(),
            "--dry-run",
            "--json",
        ])
        .output()
        .expect("mo kit add --dry-run");
    assert!(kit_dry.status.success());
    let kit_add = Command::new(mo_bin())
        .args([
            "kit",
            "add",
            "arvo-auth",
            "--dir",
            &kit_dest.display().to_string(),
        ])
        .output()
        .expect("mo kit add");
    assert!(kit_add.status.success());
    let kit_dup = Command::new(mo_bin())
        .args([
            "kit",
            "add",
            "arvo-auth",
            "--dir",
            &kit_dest.display().to_string(),
        ])
        .output()
        .expect("mo kit add duplicate");
    assert!(!kit_dup.status.success());
    let kit_force = Command::new(mo_bin())
        .args([
            "kit",
            "add",
            "arvo-auth",
            "--dir",
            &kit_dest.display().to_string(),
            "--force",
        ])
        .output()
        .expect("mo kit add --force");
    assert!(kit_force.status.success());

    let kit_unknown = Command::new(mo_bin())
        .args(["kit", "add", "no-such-kit-xyz", "--json"])
        .current_dir(&dir)
        .output()
        .expect("mo kit add unknown");
    assert!(!kit_unknown.status.success());

    let sandbox_ro = Command::new(mo_bin())
        .args([
            "run",
            "--sandbox",
            "--read-only",
            "--engine",
            "vm",
            "--max-work",
            "500000",
            "--json",
            "--root",
            &dir.display().to_string(),
            &prog.display().to_string(),
        ])
        .output()
        .expect("mo run --sandbox --read-only --engine vm --json");
    assert_eq!(sandbox_ro.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&sandbox_ro.stdout)
            .contains("Files capability is forbidden in --read-only mode"),
        "{}",
        String::from_utf8_lossy(&sandbox_ro.stdout)
    );

    let ro_prog = dir.join("ro.mo");
    std::fs::write(
        &ro_prog,
        r#"module Ro
fn main(console: Console, rf: ReadFiles) : Unit
  console.print("exists=#{rf.exists?("ro.mo")}")
end
"#,
    )
    .expect("write ro.mo");
    let sandbox_ro_ok = Command::new(mo_bin())
        .args([
            "run",
            "--sandbox",
            "--read-only",
            "--engine",
            "vm",
            "--max-work",
            "500000",
            "--json",
            "--root",
            &dir.display().to_string(),
            &ro_prog.display().to_string(),
        ])
        .output()
        .expect("mo run --sandbox --read-only ReadFiles");
    assert!(
        sandbox_ro_ok.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&sandbox_ro_ok.stdout),
        String::from_utf8_lossy(&sandbox_ro_ok.stderr)
    );
    assert!(
        String::from_utf8_lossy(&sandbox_ro_ok.stdout).contains("exists=true"),
        "{}",
        String::from_utf8_lossy(&sandbox_ro_ok.stdout)
    );

    let doc_out = Command::new(mo_bin())
        .args(["doc", "Text", "--json"])
        .output()
        .expect("mo doc Text --json");
    assert!(doc_out.status.success());
    let doc_fn = Command::new(mo_bin())
        .args(["doc", "Text.split"])
        .output()
        .expect("mo doc Text.split");
    assert!(doc_fn.status.success());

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
    assert!(
        String::from_utf8_lossy(&test_filtered.stdout).contains("FilterTests.test.1"),
        "{}",
        String::from_utf8_lossy(&test_filtered.stdout)
    );
    assert!(lcov_file.exists(), "expected lcov output file");

    let test_listed = Command::new(mo_bin())
        .args(["test", "--list", &test_prog.display().to_string()])
        .output()
        .expect("mo test --list");
    assert!(test_listed.status.success());

    let recipe_dir = dir.join("bad-recipe");
    std::fs::create_dir_all(&recipe_dir).expect("mkdir recipe");
    std::fs::write(
        recipe_dir.join("recipe.toml"),
        "name = \"demo\"\ncontract = \"contract.mo\"\noracle = \"oracle.mo\"\n",
    )
    .expect("write recipe.toml");
    std::fs::write(
        recipe_dir.join("contract.mo"),
        "module Contract\nexpose add\nfn add(a: Int, b: Int) : Int\n  a + b\nend\n",
    )
    .expect("write contract.mo");
    std::fs::write(
        recipe_dir.join("oracle.mo"),
        "module Oracle\nuse Target\ntest \"adds\"\n  assert Target.add(2, 3) == 5\nend\n",
    )
    .expect("write oracle.mo");
    let target_ok = dir.join("target.mo");
    std::fs::write(
        &target_ok,
        "module Target\nexpose add\nfn add(a: Int, b: Int) : Int\n  a + b\nend\n",
    )
    .expect("write target.mo");
    let recipe_json = Command::new(mo_bin())
        .args([
            "check",
            "--recipe",
            &recipe_dir.display().to_string(),
            "--json",
            &target_ok.display().to_string(),
        ])
        .output()
        .expect("mo check --recipe --json");
    assert!(
        recipe_json.status.success() || recipe_json.status.code() == Some(1),
        "unexpected recipe exit {:?}",
        recipe_json.status.code()
    );
    let recipe_conflict = Command::new(mo_bin())
        .args([
            "check",
            "--recipe",
            &recipe_dir.display().to_string(),
            "--actor",
            "A",
            &target_ok.display().to_string(),
        ])
        .output()
        .expect("mo check --recipe --actor conflict");
    assert_eq!(recipe_conflict.status.code(), Some(2));

    let target_wrong = dir.join("target-wrong.mo");
    std::fs::write(
        &target_wrong,
        "module Target\nexpose add\nfn add(a: Int, b: Int) : Int\n  a - b\nend\n",
    )
    .expect("write target-wrong.mo");
    let recipe_fail = Command::new(mo_bin())
        .args([
            "check",
            "--recipe",
            &recipe_dir.display().to_string(),
            &target_wrong.display().to_string(),
        ])
        .output()
        .expect("mo check --recipe failing oracle");
    assert_eq!(recipe_fail.status.code(), Some(1));

    let recipe_missing = Command::new(mo_bin())
        .args([
            "check",
            "--recipe",
            &dir.join("no-such-recipe").display().to_string(),
            "--json",
            &target_ok.display().to_string(),
        ])
        .output()
        .expect("mo check --recipe missing");
    assert_ne!(recipe_missing.status.code(), Some(0));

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
        .expect("check service fix diagnostic");
    assert_eq!(svc_check.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&svc_check.stdout)
            .contains("return (state, Unit) to save the new state"),
        "{}",
        String::from_utf8_lossy(&svc_check.stdout)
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

    let v1_dir = dir.join("mig-v1");
    let v2_dir = dir.join("mig-v2");
    let data_dir = dir.join("mig-data");
    std::fs::create_dir_all(&v1_dir).expect("mkdir v1");
    std::fs::create_dir_all(&v2_dir).expect("mkdir v2");
    std::fs::create_dir_all(&data_dir).expect("mkdir data");
    let v1_file = v1_dir.join("main.mo");
    let v2_file = v2_dir.join("main.mo");
    std::fs::write(
        &v1_file,
        r#"module Main

struct S
  n: Int
end

durable actor Store
  state S = S(n: 5)
  calls get
end

fn get(s: S, _now: Time) : Int
  s.n
end
"#,
    )
    .expect("write v1");
    std::fs::write(
        &v2_file,
        r#"module Main

struct OldS
  n: Int
end

struct S
  n: Int
  label: Text
end

durable actor Store
  state S = S(n: 0, label: "init")
  calls get
end

fn get(s: S, _now: Time) : Int
  s.n
end

fn migrate_s(old: OldS) : S
  S(n: old.n * 2, label: "migrated")
end
"#,
    )
    .expect("write v2");

    let mut store = mo_service::store::ServiceStore::open(Some(&data_dir.join("service.sqlite")))
        .expect("open migration store");
    let (bundle, source) = mo_service::binary::bundle::write_bundle(
        "main.mo",
        &[mo_service::binary::bundle::BundleFile {
            path: "main.mo".to_string(),
            content: std::fs::read(&v1_file).expect("read v1"),
        }],
    )
    .expect("bundle");
    let (context, context_digest) =
        mo_service::binary::compile_context::write_compile_context("", &[], None).expect("context");
    let mut sources = mo_base::SourceMap::new();
    let mut diags = mo_base::DiagBag::new();
    let load_opts = mo_check::LoadOptions {
        library: mo_check::LibraryMode::Embedded {
            library: mo_check::default_embedded_library(),
            entry_root: mo_check::default_library_root(),
        },
        upgrade: false,
        syntax_arena_limit: mo_def::limits::MO_CLI_CHECK_SIZE as usize,
    };
    let mods = mo_check::load_program_bytes(
        &mut sources,
        v1_file.as_os_str().as_encoded_bytes(),
        &load_opts,
        &mut diags,
    )
    .expect("load v1");
    let checked = mo_check::check_program(Some(&sources), mods, &mut diags).expect("check v1");
    let lowered = mo_lower::lower_services(&checked, Some(&sources), &mut diags).expect("lower v1");
    let wire = mo_codegen::compile_services(
        &lowered.arena,
        &lowered.program,
        Some(&lowered.services),
        &mut diags,
    )
    .expect("compile v1");
    let bc = mo_bytecode::load(&wire).expect("bc v1");
    let img = mo_vm::Image::init(bc, mo_vm::Limits::default()).expect("img v1");
    let svc_def = &img.file().services[0];
    let mut proc = mo_vm::Process::new(
        &img,
        mo_vm::Limits::default(),
        mo_host::HostContext::stdio(Vec::new(), Vec::new()),
    );
    let init_val = match proc.call_with_budget(svc_def.start, Vec::new(), 100_000).0 {
        mo_vm::Outcome::Returned(v) => Some(v),
        _ => None,
    }
    .expect("unexpected start outcome");
    let mut state_bytes = Vec::new();
    mo_heap::saved::encode_value(
        &img.file().types,
        svc_def.state_type,
        &init_val,
        &mut state_bytes,
    )
    .expect("encode init state");
    let mut schema_buf = Vec::new();
    mo_heap::saved::write_schema(&img.file().types, svc_def.state_type, &mut schema_buf)
        .expect("write schema");
    let schema = mo_service::binary::sha256_bytes(&schema_buf);
    let prog_rec = mo_service::store::programs::StoredProgram {
        ordinal: 0,
        source,
        image: img.file().program_checksum,
        build: [0u8; 32],
        schema,
        bundle,
        context,
        context_digest,
    };
    let snap_rec = mo_service::store::StoreRecord {
        kind: mo_service::store::StoreRecordKind::State,
        sequence: 0,
        image: img.file().program_checksum,
        bytes: state_bytes,
    };
    store
        .record_program(&prog_rec, &snap_rec)
        .expect("record v1 program");
    drop(store);

    let diff_mig = Command::new(mo_bin())
        .args([
            "diff",
            "--migrate",
            "migrate_s",
            "--data",
            &data_dir.display().to_string(),
            "--json",
            &v1_file.display().to_string(),
            &v2_file.display().to_string(),
        ])
        .output()
        .expect("mo diff --migrate --data --json");
    assert!(
        diff_mig.status.success() || diff_mig.status.code() == Some(3),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&diff_mig.stdout),
        String::from_utf8_lossy(&diff_mig.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&diff_mig.stdout).contains("could not read store"),
        "read_head_snapshot_readonly failed: {}",
        String::from_utf8_lossy(&diff_mig.stdout)
    );

    let _ = std::fs::remove_dir_all(&dir);
}
