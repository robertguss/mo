#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::Command;

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mo-statechart-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[test]
fn statechart_explores_task_queue_durable_actor() {
    let target = repo_root().join("services/task-queue/main.mo");
    let out = Command::new(mo_bin())
        .args([
            "statechart",
            &target.display().to_string(),
            "--max-states",
            "160",
            "--max-depth",
            "4",
        ])
        .output()
        .expect("run mo statechart");
    assert!(
        out.status.success(),
        "expected exit 0, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("durable actor Main.TaskQueue"), "{stdout}");
    assert!(stdout.contains("stateDiagram-v2"), "{stdout}");
    assert!(stdout.contains("jobs=0"), "{stdout}");
    assert!(stdout.contains("jobs=1[Ready]"), "{stdout}");
    assert!(stdout.contains("jobs=1[Leased]"), "{stdout}");

    let json_out = Command::new(mo_bin())
        .args([
            "statechart",
            &target.display().to_string(),
            "--max-states",
            "32",
            "--max-depth",
            "2",
            "--json",
        ])
        .output()
        .expect("run mo statechart --json");
    assert!(json_out.status.success());
    let jstdout = String::from_utf8_lossy(&json_out.stdout);
    assert!(jstdout.contains("\"record\":\"version\""), "{jstdout}");
    assert!(jstdout.contains("\"record\":\"statechart\""), "{jstdout}");
    assert!(jstdout.contains("\"actor\":\"TaskQueue\""), "{jstdout}");
    assert!(jstdout.contains("\"violation\":null"), "{jstdout}");
}

#[test]
fn statechart_supports_in_process_actor_and_custom_view() {
    let dir = temp_dir("inproc-view");
    let file = dir.join("main.mo");
    let src = r#"module Main

enum DoorMode
  Closed
  Open
  Locked
end

struct DoorState
  mode: DoorMode
  opens: Int
end

actor Door
  state DoorState = DoorState(mode: Closed, opens: 0)
  calls open, close, lock

  promise
    after.opens >= before.opens
  end
end

fn open(s: DoorState, _now: Time) : (DoorState, Bool)
  case s.mode
    Closed: (DoorState(mode: Open, opens: s.opens + 1), true)
    Open: (s, false)
    Locked: (s, false)
  end
end

fn close(s: DoorState, _now: Time) : (DoorState, Bool)
  case s.mode
    Open: (DoorState(mode: Closed, opens: s.opens), true)
    Closed: (s, false)
    Locked: (s, false)
  end
end

fn lock(s: DoorState, _now: Time) : (DoorState, Bool)
  case s.mode
    Closed: (DoorState(mode: Locked, opens: s.opens), true)
    Open: (s, false)
    Locked: (s, false)
  end
end

fn door_label(s: DoorState) : Text
  case s.mode
    Closed: "DOOR_CLOSED"
    Open: "DOOR_OPEN"
    Locked: "DOOR_LOCKED"
  end
end
"#;
    std::fs::write(&file, src).expect("write door.mo");

    let out = Command::new(mo_bin())
        .args([
            "statechart",
            &file.display().to_string(),
            "--view",
            "Main.door_label",
            "--max-states",
            "32",
            "--max-depth",
            "4",
        ])
        .output()
        .expect("run mo statechart --view");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("DOOR_CLOSED"), "{stdout}");
    assert!(stdout.contains("DOOR_OPEN"), "{stdout}");
    assert!(stdout.contains("DOOR_LOCKED"), "{stdout}");
    assert!(stdout.contains("-->"), "{stdout}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn statechart_finds_shortest_promise_violation_and_exports_failing_test() {
    let dir = temp_dir("broken-actor");
    let file = dir.join("main.mo");
    let exported = dir.join("repro.mo");
    let src = r#"module Main

enum VaultMode
  Sealed
  Armed
  Breached
end

struct VaultState
  mode: VaultMode
end

durable actor Vault
  state VaultState = VaultState(mode: Sealed)
  calls arm, trip

  promise
    after.mode != Breached
  end
end

fn arm(s: VaultState, _now: Time) : (VaultState, Bool)
  case s.mode
    Sealed: (VaultState(mode: Armed), true)
    Armed: (s, false)
    Breached: (s, false)
  end
end

fn trip(s: VaultState, _now: Time) : (VaultState, Bool)
  case s.mode
    Armed: (VaultState(mode: Breached), true)
    Sealed: (s, false)
    Breached: (s, false)
  end
end
"#;
    std::fs::write(&file, src).expect("write broken.mo");

    let out = Command::new(mo_bin())
        .args([
            "statechart",
            &file.display().to_string(),
            "--to-test",
            &exported.display().to_string(),
        ])
        .output()
        .expect("run mo statechart on broken actor");
    assert_eq!(out.status.code(), Some(1), "expected exit 1 on violation");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("VIOLATION (promise)"), "{stdout}");
    assert!(
        stdout.contains("Shortest counterexample (2 steps):"),
        "{stdout}"
    );
    assert!(stdout.contains("1. arm()"), "{stdout}");
    assert!(stdout.contains("2. trip()"), "{stdout}");
    assert!(stdout.contains("classDef violated"), "{stdout}");

    let allow_out = Command::new(mo_bin())
        .args([
            "statechart",
            &file.display().to_string(),
            "--allow-violations",
        ])
        .output()
        .expect("run mo statechart --allow-violations");
    assert!(allow_out.status.success());

    assert!(exported.is_file(), "exported test file must exist");
    let repro_out = Command::new(mo_bin())
        .args(["test", &exported.display().to_string()])
        .output()
        .expect("run mo test on exported counterexample");
    assert!(
        !repro_out.status.success(),
        "exported counterexample test must fail on broken actor; stdout: {}, stderr: {}",
        String::from_utf8_lossy(&repro_out.stdout),
        String::from_utf8_lossy(&repro_out.stderr)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn statechart_rejects_invalid_limits_bad_view_and_ambiguous_actors() {
    let dir = temp_dir("negative");
    let alpha = dir.join("alpha.mo");
    let beta = dir.join("beta.mo");
    let file = dir.join("main.mo");
    std::fs::write(
        &alpha,
        r#"module Alpha
expose Alpha, S(..), bad_view

struct S
  n: Int
end

actor Alpha
  state S = S(n: 0)
  calls get_a
end

fn get_a(s: S, _now: Time) : Int
  s.n
end

fn bad_view(s: S) : Int
  s.n
end
"#,
    )
    .expect("write alpha.mo");
    std::fs::write(
        &beta,
        r#"module Beta
expose Beta, S(..)

struct S
  n: Int
end

actor Beta
  state S = S(n: 1)
  calls get_b
end

fn get_b(s: S, _now: Time) : Int
  s.n
end
"#,
    )
    .expect("write beta.mo");
    std::fs::write(
        &file,
        r#"module Main
use Alpha
use Beta

fn main(_a: Alpha.Alpha, _b: Beta.Beta)
  Unit
end
"#,
    )
    .expect("write main.mo");

    let ambig = Command::new(mo_bin())
        .args(["statechart", &file.display().to_string()])
        .output()
        .expect("run ambiguous statechart");
    assert_eq!(ambig.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&ambig.stderr).contains("--actor"),
        "{}",
        String::from_utf8_lossy(&ambig.stderr)
    );

    let named = Command::new(mo_bin())
        .args([
            "statechart",
            &file.display().to_string(),
            "--actor",
            "Alpha",
        ])
        .output()
        .expect("run named statechart");
    assert!(
        named.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&named.stderr)
    );

    let bad_view = Command::new(mo_bin())
        .args([
            "statechart",
            &file.display().to_string(),
            "--actor",
            "Alpha",
            "--view",
            "Alpha.bad_view",
        ])
        .output()
        .expect("run bad --view");
    assert_eq!(bad_view.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&bad_view.stderr).contains("fn(State) : Text"),
        "{}",
        String::from_utf8_lossy(&bad_view.stderr)
    );

    let over_states = Command::new(mo_bin())
        .args([
            "statechart",
            &file.display().to_string(),
            "--actor",
            "Alpha",
            "--max-states",
            "5000",
        ])
        .output()
        .expect("run over max-states");
    assert_eq!(over_states.status.code(), Some(2));

    let over_depth = Command::new(mo_bin())
        .args([
            "statechart",
            &file.display().to_string(),
            "--actor",
            "Alpha",
            "--max-depth",
            "64",
        ])
        .output()
        .expect("run over max-depth");
    assert_eq!(over_depth.status.code(), Some(2));

    let _ = std::fs::remove_dir_all(&dir);
}
