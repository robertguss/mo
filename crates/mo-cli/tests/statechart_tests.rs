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

durable actor Door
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
    let check_repro = Command::new(mo_bin())
        .args(["check", &exported.display().to_string()])
        .output()
        .expect("mo check on exported counterexample");
    assert!(
        check_repro.status.success(),
        "exported counterexample test MUST compile cleanly!\nstdout: {}\nstderr: {}\nsource:\n{}",
        String::from_utf8_lossy(&check_repro.stdout),
        String::from_utf8_lossy(&check_repro.stderr),
        std::fs::read_to_string(&exported).unwrap_or_default()
    );
    let repro_out = Command::new(mo_bin())
        .args(["test", &exported.display().to_string()])
        .output()
        .expect("run mo test on exported counterexample");
    assert_eq!(
        repro_out.status.code(),
        Some(1),
        "exported counterexample test must fail on broken actor; stdout: {}, stderr: {}",
        String::from_utf8_lossy(&repro_out.stdout),
        String::from_utf8_lossy(&repro_out.stderr)
    );
    let repro_combined = format!(
        "{}{}",
        String::from_utf8_lossy(&repro_out.stdout),
        String::from_utf8_lossy(&repro_out.stderr)
    );
    assert!(
        repro_combined.contains("failed Repro.test.1")
            && repro_combined.contains("this assertion was false")
            && !repro_combined.contains("error E"),
        "expected runtime test failure (not compile error): {repro_combined}"
    );

    let fixed_src = std::fs::read_to_string(&exported)
        .expect("read repro.mo")
        .replace(
            "Armed: (VaultState(mode: Breached), true)",
            "Armed: (VaultState(mode: Armed), false)",
        );
    std::fs::write(&exported, fixed_src).expect("write fixed repro.mo");
    let fixed_out = Command::new(mo_bin())
        .args(["test", &exported.display().to_string()])
        .output()
        .expect("run mo test on fixed counterexample");
    assert!(
        fixed_out.status.success(),
        "fixing the actor must make the exported regression test pass; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&fixed_out.stdout),
        String::from_utf8_lossy(&fixed_out.stderr)
    );

    let vjson = Command::new(mo_bin())
        .args(["statechart", "--json", &file.display().to_string()])
        .output()
        .expect("run mo statechart --json on violation");
    assert_eq!(vjson.status.code(), Some(1));
    let vstdout = String::from_utf8_lossy(&vjson.stdout);
    let sc_line = vstdout
        .lines()
        .find(|l| l.contains("\"record\":\"statechart\""))
        .expect("statechart JSON line");
    let extract_u64 = |line: &str, key: &str| -> u64 {
        let pat = format!("\"{key}\":");
        let rest = line.split_once(&pat).expect("key").1;
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse().expect("u64")
    };
    let concrete = extract_u64(sc_line, "concrete_states");
    let projected = extract_u64(sc_line, "projected_states");
    let max_depth = extract_u64(sc_line, "max_depth_reached");
    assert!(
        projected <= concrete,
        "projected_states ({projected}) must be <= concrete_states ({concrete}): {sc_line}"
    );
    assert!(
        max_depth >= 2,
        "max_depth_reached ({max_depth}) must reflect 2-step counterexample: {sc_line}"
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

durable actor Alpha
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

durable actor Beta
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

    let overwrite_self = Command::new(mo_bin())
        .args([
            "statechart",
            &file.display().to_string(),
            "--actor",
            "Alpha",
            "--to-test",
            &file.display().to_string(),
        ])
        .output()
        .expect("refuse overwriting input file");
    assert_eq!(overwrite_self.status.code(), Some(2));

    let bad_view_json = Command::new(mo_bin())
        .args([
            "statechart",
            "--json",
            &file.display().to_string(),
            "--actor",
            "Alpha",
            "--view",
            "Alpha.bad_view",
        ])
        .output()
        .expect("bad view emits JSON error");
    assert_eq!(bad_view_json.status.code(), Some(1));
    let bvj = String::from_utf8_lossy(&bad_view_json.stdout);
    assert!(bvj.contains("\"record\":\"version\""), "{bvj}");
    assert!(bvj.contains("\"record\":\"error\""), "{bvj}");

    let help_out = Command::new(mo_bin())
        .args(["statechart", "--help"])
        .output()
        .expect("mo statechart --help");
    assert!(help_out.status.success());
    assert!(
        String::from_utf8_lossy(&help_out.stdout).contains("BFS exploration depth"),
        "{}",
        String::from_utf8_lossy(&help_out.stdout)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn statechart_catches_option_payload_promise_on_call_and_timer_violations() {
    let dir = temp_dir("payload-timer");
    let opt_file = dir.join("main.mo");
    let opt_repro = dir.join("opt-repro.mo");
    std::fs::write(
        &opt_file,
        r#"module Main

struct BoxState
  value: Int
end

durable actor OptBox
  state BoxState = BoxState(value: 0)
  calls apply

  promise on apply
    reply >= 0
  end
end

fn apply(s: BoxState, _now: Time, opt: Option(Int), n: Int, flag: Bool) : (BoxState, Int)
  case opt
    Some(_): (BoxState(value: s.value + 1), -1)
    None:
      if flag
        (BoxState(value: s.value + n), 1)
      else
        (s, 0)
      end
  end
end
"#,
    )
    .expect("write opt_file");

    let opt_out = Command::new(mo_bin())
        .args([
            "statechart",
            &opt_file.display().to_string(),
            "--to-test",
            &opt_repro.display().to_string(),
        ])
        .output()
        .expect("statechart with Option(Int) payload enum");
    assert_eq!(
        opt_out.status.code(),
        Some(1),
        "must find Some(_) bug; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&opt_out.stdout),
        String::from_utf8_lossy(&opt_out.stderr)
    );
    let check_opt = Command::new(mo_bin())
        .args(["check", &opt_repro.display().to_string()])
        .output()
        .expect("mo check opt-repro.mo");
    assert!(
        check_opt.status.success(),
        "opt-repro.mo must compile cleanly:\n{}\nstdout: {}\nstderr: {}",
        std::fs::read_to_string(&opt_repro).unwrap_or_default(),
        String::from_utf8_lossy(&check_opt.stdout),
        String::from_utf8_lossy(&check_opt.stderr)
    );
    let test_opt = Command::new(mo_bin())
        .args(["test", &opt_repro.display().to_string()])
        .output()
        .expect("mo test opt-repro.mo");
    assert_eq!(test_opt.status.code(), Some(1));

    let timer_file = dir.join("ticker.mo");
    let timer_repro = dir.join("ticker-repro.mo");
    std::fs::write(
        &timer_file,
        r#"module Ticker

struct TickState
  ticks: Int
end

durable actor TickerActor
  state TickState = TickState(ticks: 0)
  calls noop
  every 1.minute tick

  promise
    after.ticks <= 2
  end
end

fn noop(s: TickState, _now: Time) : Int
  s.ticks
end

fn tick(s: TickState, _now: Time) : TickState
  TickState(ticks: s.ticks + 1)
end
"#,
    )
    .expect("write ticker.mo");

    let tick_out = Command::new(mo_bin())
        .args([
            "statechart",
            &timer_file.display().to_string(),
            "--to-test",
            &timer_repro.display().to_string(),
        ])
        .output()
        .expect("statechart with timer violation");
    assert_eq!(
        tick_out.status.code(),
        Some(1),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&tick_out.stdout),
        String::from_utf8_lossy(&tick_out.stderr)
    );
    let check_tick = Command::new(mo_bin())
        .args(["check", &timer_repro.display().to_string()])
        .output()
        .expect("mo check ticker-repro.mo");
    assert!(
        check_tick.status.success(),
        "ticker-repro.mo must compile cleanly:\n{}\nstdout: {}\nstderr: {}",
        std::fs::read_to_string(&timer_repro).unwrap_or_default(),
        String::from_utf8_lossy(&check_tick.stdout),
        String::from_utf8_lossy(&check_tick.stderr)
    );
    let test_tick = Command::new(mo_bin())
        .args(["test", &timer_repro.display().to_string()])
        .output()
        .expect("mo test ticker-repro.mo");
    assert_eq!(test_tick.status.code(), Some(1));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn statechart_explores_rich_input_types_and_custom_view_projection() {
    let dir = temp_dir("rich-types");
    let src = dir.join("rich-actor.mo");
    std::fs::write(
        &src,
        r##"module RichActor

enum Mode
  Idle
  Active(level: Int)
  Tagged(name: Text, flag: Bool)
end

struct Config
  flag: Bool
  letter: Char
  amount: Decimal
  ratio: Float
  note: Option(Text)
  pair: (Int, Bool)
  items: List(Int)
end

struct S
  mode: Mode
  count: Int
  labels: Set(Text)
  scores: Map(Text, Int)
end

durable actor Machine
  state S = S(mode: Idle, count: 0, labels: Set.empty, scores: {})
  calls step_cfg, step_bytes, step_mode, step_time

  promise on step_cfg
    after.count >= before.count
  end
end

fn step_cfg(s: S, _now: Time, cfg: Config) : (S, Int)
  next = if cfg.flag
    s.count + 1
  else
    s.count
  end
  lbls = case cfg.note
    Some(n): s.labels.add(n)
    None: s.labels
  end
  _ = cfg.letter
  _ = cfg.amount
  _ = cfg.ratio
  _ = cfg.pair
  _ = cfg.items
  (S(mode: s.mode, count: next, labels: lbls, scores: s.scores), next)
end

fn step_bytes(s: S, _now: Time, raw: Bytes, tag: Byte) : (S, Int)
  _ = tag
  (s, raw.size)
end

fn step_mode(s: S, _now: Time, m: Mode) : (S, Int)
  (S(mode: m, count: s.count, labels: s.labels, scores: s.scores), s.count)
end

fn step_time(s: S, _now: Time, d: Duration, at: Time) : (S, Int)
  _ = d
  _ = at
  (s, s.count)
end

fn view_mode(s: S) : Text
  case s.mode
    Idle: "idle:#{s.count}"
    Active(level: _): "active:#{s.count}"
    Tagged(name: _, flag: _): "tagged:#{s.count}"
  end
end
"##,
    )
    .expect("write rich-actor.mo");

    let out = Command::new(mo_bin())
        .args([
            "statechart",
            "--max-states",
            "25",
            "--view",
            "RichActor.view_mode",
            "--json",
            &src.display().to_string(),
        ])
        .output()
        .expect("run statechart on rich actor");
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"concrete_states\":25"), "{stdout}");
    assert!(stdout.contains("idle=0"), "{stdout}");

    let mermaid = Command::new(mo_bin())
        .args([
            "statechart",
            "--max-states",
            "15",
            &src.display().to_string(),
        ])
        .output()
        .expect("run statechart mermaid");
    assert!(mermaid.status.success());
    assert!(String::from_utf8_lossy(&mermaid.stdout).contains("stateDiagram-v2"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn statechart_feeds_harvested_scalars_into_record_args_and_explores_post_expiry_transitions() {
    let dir = temp_dir("statechart-phase33");
    let rec_src = dir.join("record-harvest.mo");
    std::fs::write(
        &rec_src,
        r#"module RecordHarvest

struct ClaimReq
  token: Int
  label: Text
end

struct VaultState
  secret: Int
  breached: Bool
end

durable actor Vault
  state VaultState = VaultState(secret: 777, breached: false)
  calls claim

  promise
    not after.breached
  end
end

fn claim(s: VaultState, _now: Time, req: ClaimReq) : (VaultState, Bool)
  if req.token == s.secret
    (VaultState(secret: s.secret, breached: true), true)
  else
    (s, false)
  end
end
"#,
    )
    .expect("write record_harvest.mo");

    let rec_out = Command::new(mo_bin())
        .args(["statechart", &rec_src.display().to_string(), "--json"])
        .output()
        .expect("run statechart on record_harvest");
    assert_eq!(
        rec_out.status.code(),
        Some(1),
        "expected harvested scalar inside Record arg to trigger violation; stdout={} stderr={}",
        String::from_utf8_lossy(&rec_out.stdout),
        String::from_utf8_lossy(&rec_out.stderr)
    );
    let rec_stdout = String::from_utf8_lossy(&rec_out.stdout);
    assert!(rec_stdout.contains("\"kind\":\"promise\""), "{rec_stdout}");
    assert!(rec_stdout.contains("777"), "{rec_stdout}");

    let expiry_src = dir.join("expiry-seen.mo");
    std::fs::write(
        &expiry_src,
        r#"module ExpirySeen

struct LeaseState
  expires_at: Option(Time)
  expired_claim: Bool
end

durable actor Lease
  state LeaseState = LeaseState(expires_at: None, expired_claim: false)
  calls acquire, touch
  every 5.seconds tick

  promise
    not after.expired_claim
  end
end

fn acquire(s: LeaseState, now: Time) : (LeaseState, Bool)
  case s.expires_at
    None: (LeaseState(expires_at: Some(now + 10.seconds), expired_claim: false), true)
    Some(_): (s, false)
  end
end

fn touch(s: LeaseState, now: Time) : (LeaseState, Bool)
  case s.expires_at
    Some(exp):
      if now > exp
        (LeaseState(expires_at: s.expires_at, expired_claim: true), true)
      else
        (s, false)
      end
    None: (s, false)
  end
end

fn tick(s: LeaseState, _now: Time) : LeaseState
  s
end
"#,
    )
    .expect("write expiry_seen.mo");

    let exp_out = Command::new(mo_bin())
        .args([
            "statechart",
            &expiry_src.display().to_string(),
            "--max-depth",
            "6",
            "--json",
        ])
        .output()
        .expect("run statechart on expiry_seen");
    assert_eq!(
        exp_out.status.code(),
        Some(1),
        "expected post-expiry transition after no-op timer advance to trigger violation; stdout={} stderr={}",
        String::from_utf8_lossy(&exp_out.stdout),
        String::from_utf8_lossy(&exp_out.stderr)
    );
    let exp_stdout = String::from_utf8_lossy(&exp_out.stdout);
    assert!(exp_stdout.contains("\"kind\":\"promise\""), "{exp_stdout}");
    assert!(exp_stdout.contains("touch"), "{exp_stdout}");

    let _ = std::fs::remove_dir_all(&dir);
}
