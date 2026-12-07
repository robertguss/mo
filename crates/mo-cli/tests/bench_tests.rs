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

    let _ = std::fs::remove_dir_all(&dir);
}
