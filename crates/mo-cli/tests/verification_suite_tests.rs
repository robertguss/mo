#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mo-phase54-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn run_git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_AUTHOR_NAME", "Mo Test")
        .env("GIT_AUTHOR_EMAIL", "mo@example.com")
        .env("GIT_COMMITTER_NAME", "Mo Test")
        .env("GIT_COMMITTER_EMAIL", "mo@example.com")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    assert!(status.is_ok_and(|s| s.success()), "git {args:?} failed");
}

#[test]
fn black_box_boundary_module_enforces_isolation_and_receipt_counts() {
    let dir = temp_dir("black-box");
    let ledger = dir.join("ledger.mo");
    std::fs::write(
        &ledger,
        r#"module Ledger
expose Account, open_account, balance

struct Account
  cents: Int
end

fn secret_bonus() : Int
  99
end

fn open_account(initial: Int) : Account
  Account(cents: initial)
end

fn balance(acc: Account) : Int
  acc.cents
end

test "white box can reach private helper"
  assert secret_bonus() == 99
end
"#,
    )
    .expect("write ledger.mo");

    let bb = dir.join("ledger_test.mo");
    std::fs::write(
        &bb,
        r#"module LedgerTest
use Ledger

test "black box uses exposed api only"
  acc = Ledger.open_account(50)
  assert Ledger.balance(acc) == 50
end
"#,
    )
    .expect("write ledger_test.mo");

    let all_out = Command::new(mo_bin())
        .args(["test", "--receipt", "--json", &ledger.display().to_string()])
        .output()
        .expect("run mo test with auto-discovered *_test.mo");
    assert!(
        all_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&all_out.stderr)
    );
    let j = String::from_utf8_lossy(&all_out.stdout);
    let rec = j
        .lines()
        .find(|l| l.contains("\"record\":\"receipt\""))
        .expect("receipt line");
    assert!(
        rec.contains("\"white_box_tests\":{\"passed\":1,\"total\":1}"),
        "{rec}"
    );
    assert!(
        rec.contains("\"black_box_tests\":{\"passed\":1,\"total\":1}"),
        "{rec}"
    );

    let bb_only = Command::new(mo_bin())
        .args([
            "test",
            "--black-box",
            "--receipt",
            "--json",
            &ledger.display().to_string(),
        ])
        .output()
        .expect("run mo test --black-box");
    assert!(
        bb_only.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&bb_only.stderr)
    );
    let jbb = String::from_utf8_lossy(&bb_only.stdout);
    let rec_bb = jbb
        .lines()
        .find(|l| l.contains("\"record\":\"receipt\""))
        .expect("black-box receipt line");
    assert!(
        rec_bb.contains("\"white_box_tests\":{\"passed\":0,\"total\":0}"),
        "{rec_bb}"
    );
    assert!(
        rec_bb.contains("\"black_box_tests\":{\"passed\":1,\"total\":1}"),
        "{rec_bb}"
    );

    let bad_priv = dir.join("bad-priv_test.mo");
    std::fs::write(
        &bad_priv,
        r#"module BadPrivTest
use Ledger

test "cannot call private helper"
  assert Ledger.secret_bonus() == 99
end
"#,
    )
    .expect("write bad-priv_test.mo");
    let priv_out = Command::new(mo_bin())
        .args(["check", &bad_priv.display().to_string()])
        .output()
        .expect("check private helper access");
    assert!(
        !priv_out.status.success(),
        "must reject private function access"
    );
    let _ = std::fs::remove_file(&bad_priv);

    let bad_opaque = dir.join("bad-opaque_test.mo");
    std::fs::write(
        &bad_opaque,
        r#"module BadOpaqueTest
use Ledger

test "cannot read opaque field"
  acc = Ledger.open_account(10)
  assert acc.cents == 10
end
"#,
    )
    .expect("write bad-opaque_test.mo");
    let opaque_out = Command::new(mo_bin())
        .args(["check", &bad_opaque.display().to_string()])
        .output()
        .expect("check opaque field access");
    assert!(
        !opaque_out.status.success(),
        "must reject opaque field read"
    );
    let _ = std::fs::remove_file(&bad_opaque);

    let bad_main = dir.join("bad-main_test.mo");
    std::fs::write(
        &bad_main,
        r#"module BadMainTest
fn main()
  Unit
end
"#,
    )
    .expect("write bad-main_test.mo");
    let main_out = Command::new(mo_bin())
        .args(["check", &bad_main.display().to_string()])
        .output()
        .expect("check main in *_test.mo");
    assert!(!main_out.status.success(), "must reject main in *_test.mo");
    assert!(
        String::from_utf8_lossy(&main_out.stderr).contains("cannot define main"),
        "{}",
        String::from_utf8_lossy(&main_out.stderr)
    );
    let _ = std::fs::remove_file(&bad_main);

    let kebab = dir.join("web-test.mo");
    std::fs::write(
        &kebab,
        r#"module WebTest
fn main()
  Unit
end
"#,
    )
    .expect("write web-test.mo");
    let kebab_out = Command::new(mo_bin())
        .args(["check", &kebab.display().to_string()])
        .output()
        .expect("check kebab-case web-test.mo");
    assert!(
        kebab_out.status.success(),
        "kebab-case *-test.mo must remain a normal module, stderr: {}",
        String::from_utf8_lossy(&kebab_out.stderr)
    );
    let _ = std::fs::remove_file(&kebab);

    let bad_prod = dir.join("importer.mo");
    std::fs::write(
        &bad_prod,
        r#"module Importer
use LedgerTest
fn main()
  Unit
end
"#,
    )
    .expect("write importer.mo");
    let imp_out = Command::new(mo_bin())
        .args(["check", &bad_prod.display().to_string()])
        .output()
        .expect("check prod importing *_test.mo");
    assert!(
        !imp_out.status.success(),
        "production module must not import *_test.mo"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mutants_changed_scopes_mutation_checks_to_git_modified_functions() {
    let repo = temp_dir("mutants-changed");
    let main_mo = repo.join("main.mo");
    let initial = r#"module Main

fn untouched(n: Int) : Int
  n + 10
end

fn edited(n: Int) : Int
  n + 1
end

test "only tests edited"
  assert edited(4) == 5
end
"#;
    std::fs::write(&main_mo, initial).expect("write initial main.mo");
    run_git(&repo, &["init"]);
    run_git(&repo, &["add", "main.mo"]);
    run_git(&repo, &["commit", "-m", "initial"]);

    let modified = initial.replace("  n + 1\n", "  n + 2\n").replace(
        "  assert edited(4) == 5\n",
        "  assert edited(4) == 6\n  assert edited(0) == 2\n",
    );
    std::fs::write(&main_mo, &modified).expect("write modified main.mo");

    let listed = Command::new(mo_bin())
        .args([
            "test",
            "--mutants",
            "--changed",
            "--list",
            &main_mo.display().to_string(),
        ])
        .output()
        .expect("run mo test --mutants --changed --list");
    assert!(
        listed.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let lout = String::from_utf8_lossy(&listed.stdout);
    assert!(lout.contains("Main.edited"), "{lout}");
    assert!(
        !lout.contains("mutant ")
            || !lout
                .lines()
                .any(|l| l.starts_with("mutant ") && l.contains("Main.untouched")),
        "untouched function must not be mutated:\n{lout}"
    );

    let run_changed = Command::new(mo_bin())
        .args([
            "test",
            "--mutants",
            "--changed",
            "--receipt",
            "--json",
            &main_mo.display().to_string(),
        ])
        .output()
        .expect("run mo test --mutants --changed --receipt --json");
    assert!(
        run_changed.status.success(),
        "changed-only mutants must pass even though untouched has no tests; stdout: {}, stderr: {}",
        String::from_utf8_lossy(&run_changed.stdout),
        String::from_utf8_lossy(&run_changed.stderr)
    );
    let j = String::from_utf8_lossy(&run_changed.stdout);
    let rec = j
        .lines()
        .find(|l| l.contains("\"record\":\"receipt\""))
        .expect("receipt line");
    assert!(rec.contains("\"scope\":\"changed\""), "{rec}");
    assert!(rec.contains("\"survived\":0"), "{rec}");

    let weak = modified.replace(
        "  assert edited(4) == 6\n  assert edited(0) == 2\n",
        "  assert edited(0) >= 0\n",
    );
    std::fs::write(&main_mo, &weak).expect("write weak test");
    let fail_changed = Command::new(mo_bin())
        .args([
            "test",
            "--mutants",
            "--changed",
            &main_mo.display().to_string(),
        ])
        .output()
        .expect("run mo test --mutants --changed with weak test");
    assert!(
        !fail_changed.status.success(),
        "weak test on edited function must fail --mutants --changed"
    );

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn vopr_sim_chaos_detects_duplicate_delivery_deterministically_and_populates_receipt() {
    let dir = temp_dir("vopr-chaos");
    let broken = dir.join("main.mo");
    std::fs::write(
        &broken,
        r#"module Main
use Process

test "non-idempotent counter breaks under duplicate delivery"
  procs = Processes.simulated(1)
  (parent, parent_inbox) = Processes.open_mailbox[Int](procs, 16) or stop "mb"
  worker = Process.spawn[Int](procs, fn(inbox)
    var count = 0
    for _ in 0..8
      case inbox.receive(50.milliseconds)
        Ok(n): count += n
        Error(_): break
      end
    end
    case parent.send(count)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn"
  for _ in 0..4
    case worker.send(1)
      Ok(_): Unit
      Error(_): Unit
    end
  end
  total = case parent_inbox.receive(500.milliseconds)
    Ok(v): v
    Error(_): -1
  end
  assert total == 4
end
"#,
    )
    .expect("write broken vopr test");

    let run1 = Command::new(mo_bin())
        .args([
            "test",
            "--sim",
            "--chaos",
            "--seed",
            "7",
            "--sim-runs",
            "4",
            "--receipt",
            "--json",
            &broken.display().to_string(),
        ])
        .output()
        .expect("run VOPR --sim --chaos #1");
    let run2 = Command::new(mo_bin())
        .args([
            "test",
            "--sim",
            "--chaos",
            "--seed",
            "7",
            "--sim-runs",
            "4",
            "--receipt",
            "--json",
            &broken.display().to_string(),
        ])
        .output()
        .expect("run VOPR --sim --chaos #2");
    assert!(
        !run1.status.success(),
        "VOPR --sim --chaos must catch duplicate delivery bug"
    );
    assert_eq!(run1.status.code(), run2.status.code());

    let j1 = String::from_utf8_lossy(&run1.stdout);
    let j2 = String::from_utf8_lossy(&run2.stdout);
    let rec1 = j1
        .lines()
        .find(|l| l.contains("\"record\":\"receipt\""))
        .expect("receipt line 1");
    let rec2 = j2
        .lines()
        .find(|l| l.contains("\"record\":\"receipt\""))
        .expect("receipt line 2");
    assert_eq!(
        rec1, rec2,
        "VOPR --sim --chaos receipt must be deterministic"
    );
    assert!(rec1.contains("\"verdict\":\"FAIL\""), "{rec1}");
    assert!(rec1.contains("\"seed\":7,\"chaos\":true"), "{rec1}");
    assert!(
        !rec1.contains("\"duplicates\":0"),
        "VOPR --sim --chaos must inject duplicates: {rec1}"
    );
    assert!(
        j1.contains("minimal faults"),
        "expected minimal fault trace: {j1}"
    );

    let crash_file = dir.join("supervised.mo");
    std::fs::write(
        &crash_file,
        r#"module Supervised
use Process

test "supervised worker experiences simulated crash under --sim --chaos"
  procs = Processes.simulated(1)
  (sup_pid, sup_inbox) = Processes.open_mailbox[Int](procs, 32) or stop "mb"
  case sup_inbox.trap_exits(true)
    Ok(_): Unit
    Error(_): stop "trap"
  end
  worker = Process.spawn_linked[Int](procs, fn(inbox)
    for _ in 0..12
      case inbox.receive(50.milliseconds)
        Ok(n):
          case sup_pid.send(n)
            Ok(_): Unit
            Error(_): Unit
          end
        Error(_): break
      end
    end
  end) or stop "spawn"
  for i in 0..10
    case worker.send(i)
      Ok(_): Unit
      Error(_): Unit
    end
  end
  var got = 0
  for _ in 0..12
    case sup_inbox.receive_signal(100.milliseconds)
      Ok(Process.Message(_)): got += 1
      else: break
    end
  end
  assert got >= 0
end
"#,
    )
    .expect("write supervised.mo");

    let sup_out = Command::new(mo_bin())
        .args([
            "test",
            "--sim",
            "--chaos",
            "--seed",
            "1",
            "--sim-runs",
            "8",
            "--receipt",
            "--json",
            &crash_file.display().to_string(),
        ])
        .output()
        .expect("run supervised worker under --sim --chaos");
    assert!(
        sup_out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&sup_out.stdout),
        String::from_utf8_lossy(&sup_out.stderr)
    );
    let sj = String::from_utf8_lossy(&sup_out.stdout);
    let srec = sj
        .lines()
        .find(|l| l.contains("\"record\":\"receipt\""))
        .expect("supervised receipt");
    assert!(
        !srec.contains("\"crashes\":0"),
        "expected supervised worker crashes > 0 under --sim --chaos: {srec}"
    );

    let bad_combo = Command::new(mo_bin())
        .args([
            "test",
            "--sim",
            "--chaos",
            "--chaos-runs",
            "4",
            &crash_file.display().to_string(),
        ])
        .output()
        .expect("--chaos-runs with --sim rejected");
    assert_eq!(bad_combo.status.code(), Some(2));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mutants_changed_hardening_against_ext_diff_rce_hunk_hijack_and_literal_underscore_test() {
    let repo = temp_dir("git-hardening");
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);

    let pwn_marker = repo.join("pwned.txt");
    let ext_diff_cmd = format!("touch {}", pwn_marker.display());
    run_git(&["config", "diff.external", &ext_diff_cmd]);
    run_git(&["config", "diff.noprefix", "true"]);

    let main_mo = repo.join("main.mo");
    let v1 = r#"module Main

fn untouched(x: Int) : Int
  x + 1
end

fn target(x: Int) : Int
  x + 2
end

test "base"
  assert untouched(1) == 2
  assert target(1) == 3
end
"#;
    std::fs::write(&main_mo, v1).expect("write v1");
    std::fs::write(repo.join("_test.mo"), "module Invalid\n").expect("write literal _test.mo");
    run_git(&["add", "main.mo"]);
    run_git(&["commit", "-q", "-m", "init"]);

    let zero_out = Command::new(mo_bin())
        .args([
            "test",
            "--mutants",
            "--changed",
            "--receipt",
            "--json",
            &main_mo.display().to_string(),
        ])
        .output()
        .expect("0 mutants changed receipt");
    assert!(
        zero_out.status.success(),
        "literal _test.mo must be ignored and clean tree must pass; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&zero_out.stdout),
        String::from_utf8_lossy(&zero_out.stderr)
    );
    assert!(
        !pwn_marker.exists(),
        "repo-local .git/config diff.external MUST NOT execute!"
    );
    let zj = String::from_utf8_lossy(&zero_out.stdout);
    assert!(
        zj.contains("\"kill_rate_pct\":null"),
        "0 tried mutants must report kill_rate_pct: null, not 100.0: {zj}"
    );

    let v2 = r#"module Main

fn untouched(x: Int) : Int
  x + 1
end

fn trick() : Text
  "++ /dev/null"
end

fn target(x: Int) : Int
  x + 3
end

test "base"
  assert untouched(1) == 2
  assert trick() == "++ /dev/null"
  assert target(1) == 4
end
"#;
    std::fs::write(&main_mo, v2).expect("write v2 with ++ /dev/null");
    let list_hijack = Command::new(mo_bin())
        .args([
            "test",
            "--list",
            "--mutants",
            "--changed",
            &main_mo.display().to_string(),
        ])
        .output()
        .expect("list mutants after ++ /dev/null line");
    assert!(
        list_hijack.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&list_hijack.stderr)
    );
    let list_text = String::from_utf8_lossy(&list_hijack.stdout);
    assert!(
        list_text.contains("Main.target"),
        "added '++ /dev/null' line must NOT hijack diff parser and drop Main.target: {list_text}"
    );
    assert!(
        list_text.contains("function Main.untouched: 0 mutants"),
        "{list_text}"
    );
    assert!(!pwn_marker.exists());

    let bad_base = Command::new(mo_bin())
        .args([
            "test",
            "--mutants",
            "--changed",
            "--base",
            "main.mo",
            &main_mo.display().to_string(),
        ])
        .output()
        .expect("--base main.mo must fail as invalid ref, not act as pathspec");
    assert!(!bad_base.status.success());

    let _ = std::fs::remove_dir_all(&repo);
}
