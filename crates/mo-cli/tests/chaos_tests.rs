#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mo-chaos-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn write_main(dir: &std::path::Path, source: &str) -> Result<PathBuf, Box<dyn Error>> {
    let sub = dir.join("app");
    fs::create_dir_all(&sub)?;
    let file = sub.join("main.mo");
    fs::write(&file, source)?;
    Ok(file)
}

fn run_mo(args: &[&str]) -> Result<std::process::Output, Box<dyn Error>> {
    Ok(Command::new(mo_bin()).args(args).output()?)
}

const CRASH_SOURCE: &str = r#"module Main

fn big_bytes() : Bytes
  var out = Bytes.zeroed(0)
  for i in 0..1024
    out = out.concat(Bytes.from_u32_be(i))
  end
  out
end

test "crash keeps synced and tears unsynced"
  files = Files.in_memory({})
  walr = files.open("wal.bin")
  case walr
    Ok(wal):
      _w = wal.write_at(0, "HEAD".bytes)
      _s = wal.sync
    Error(_e):
      assert false
  end
  big = big_bytes()
  _wb = files.write_bytes("dirty.bin", big)
  var intact = 0
  var torn = 0
  for seed in 1..21
    crashed = Files.crash(files, seed)
    case crashed.read_text("wal.bin")
      Ok(t):
        if t == "HEAD"
          intact = intact + 1
        end
      Error(_e):
        intact = intact + 0
    end
    case crashed.read_bytes("dirty.bin")
      Ok(b):
        if b != big
          torn = torn + 1
        end
      Error(_e):
        torn = torn + 1
    end
  end
  assert intact == 20
  assert torn > 0
end
"#;

const COMBINATORS_SOURCE: &str = r#"module Main

test "network chaos injects deterministic errors"
  net = Network.fake({})
  chaos1 = Network.with_chaos(net, 42, 100)
  chaos2 = Network.with_chaos(net, 42, 100)
  r1 = chaos1.connect("example.com", 80, 1.seconds)
  r2 = chaos2.connect("example.com", 80, 1.seconds)
  case r1
    Ok(_c):
      assert false
    Error(_e):
      assert true
  end
  case r2
    Ok(_c):
      assert false
    Error(_e):
      assert true
  end
end

test "sqlite chaos injects deterministic errors"
  sq = Sqlite.with_chaos(Sqlite.fake(), 42, 100)
  case sq.open("test.db")
    Ok(db):
      case db.run("CREATE TABLE t (x INTEGER)", [])
        Ok(_u):
          assert false
        Error(_e):
          assert true
      end
    Error(_e):
      assert false
  end
end

test "clock jitter is deterministic"
  c1 = Clock.with_jitter(Clock.fixed(Time.parse("2026-01-01T00:00:00Z") or stop "t"), 42, 50.milliseconds)
  c2 = Clock.with_jitter(Clock.fixed(Time.parse("2026-01-01T00:00:00Z") or stop "t"), 42, 50.milliseconds)
  assert c1.now == c2.now
  assert c1.now == c2.now
  assert c1.now == c2.now
end
"#;

const SPEC_ONLY_MAIN: &str = r#"module Main

fn main() : Int
  net = Network.fake({})
  _c = Network.with_chaos(net, 42, 100)
  0
end
"#;

const FRAGILE_SOURCE: &str = r#"module Main

test "fragile sqlite handler"
  sq = Sqlite.fake()
  case sq.open("test.db")
    Ok(db):
      case db.run("CREATE TABLE t (x INTEGER)", [])
        Ok(_u):
          case db.run("INSERT INTO t VALUES (1)", [])
            Ok(_u2):
              assert true
            Error(_e):
              assert false
          end
        Error(_e):
          assert false
      end
    Error(_e):
      assert false
  end
end
"#;

#[test]
fn files_crash_catches_unsynced_writes_and_preserves_synced_writes() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("crash")?;
    let file = write_main(&dir, CRASH_SOURCE)?;
    let out = run_mo(&["test", file.to_str().ok_or("utf8")?])?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "crash test passes: {stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("1 passed, 0 failed, 0 stopped"), "{stdout}");
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn explicit_chaos_combinators_network_sqlite_clock() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("combinators")?;
    let file = write_main(&dir, COMBINATORS_SOURCE)?;
    let out = run_mo(&["test", file.to_str().ok_or("utf8")?])?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "combinator tests pass: {stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("3 passed, 0 failed, 0 stopped"), "{stdout}");

    let spec_file = write_main(&dir, SPEC_ONLY_MAIN)?;
    let check = run_mo(&["check", spec_file.to_str().ok_or("utf8")?])?;
    assert!(
        !check.status.success(),
        "spec-only combinator rejected in fn main"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    assert!(
        combined.contains("outside any test"),
        "spec-only diagnostic: {combined}"
    );
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn mo_test_chaos_finds_fragile_handler_and_shrinks_faults() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("fragile")?;
    let file = write_main(&dir, FRAGILE_SOURCE)?;
    let plain = run_mo(&["test", file.to_str().ok_or("utf8")?])?;
    let plain_out = String::from_utf8_lossy(&plain.stdout);
    assert!(plain.status.success(), "plain mo test passes: {plain_out}");
    assert!(
        plain_out.contains("1 passed, 0 failed, 0 stopped"),
        "{plain_out}"
    );

    let chaos = run_mo(&[
        "test",
        "--chaos",
        "--seed",
        "1",
        "--chaos-runs",
        "8",
        file.to_str().ok_or("utf8")?,
    ])?;
    let chaos_out = String::from_utf8_lossy(&chaos.stdout);
    assert!(
        !chaos.status.success(),
        "chaos run fails the fragile test: {chaos_out}"
    );
    assert!(
        chaos_out.contains("chaos seed"),
        "seed reported: {chaos_out}"
    );
    assert!(
        chaos_out.contains("minimal chaos faults (1 of"),
        "shrunk to one fault: {chaos_out}"
    );
    assert!(
        chaos_out.contains("Sqlite.run"),
        "fault kind reported: {chaos_out}"
    );
    assert!(
        chaos_out.contains("reproduce: mo test --chaos --seed"),
        "reproducer printed: {chaos_out}"
    );
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn chaos_injects_typed_file_handle_errors_read_errors_and_clock_jumps() -> Result<(), Box<dyn Error>>
{
    let dir = temp_dir("file-clock-chaos")?;
    let file_handle_src = r#"module Main

test "write_at read_at sync return typed Text path on chaos"
  files = Files.in_memory({"wal.bin": "seed"})
  case files.open("wal.bin")
    Ok(f):
      case f.write_at(0, "ABCD".bytes)
        Ok(_): assert true
        Error(FileError.Failed(path: p, reason: _)): assert p == "wal.bin"
        Error(_): assert false
      end
      case f.read_at(0, 4)
        Ok(_): assert true
        Error(FileError.Failed(path: p, reason: _)): assert p == "wal.bin"
        Error(_): assert false
      end
      case f.sync
        Ok(_): assert true
        Error(FileError.Failed(path: p, reason: _)): assert p == "wal.bin"
        Error(_): assert false
      end
    Error(FileError.Failed(path: p, reason: _)):
      assert p == "wal.bin"
    Error(_):
      assert false
  end
  case files.read_text("wal.bin")
    Ok(_): assert true
    Error(FileError.Failed(path: p, reason: _)): assert p == "wal.bin"
    Error(_): assert false
  end
end
"#;
    let file = write_main(&dir, file_handle_src)?;
    let out = run_mo(&[
        "test",
        "--chaos",
        "--seed",
        "1",
        "--chaos-runs",
        "8",
        "--sim-rate",
        "50",
        "--jobs",
        "4",
        file.to_str().ok_or("utf8")?,
    ])?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "typed FileError paths under chaos must pass: {stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let clock_src = r#"module Main

test "fragile frozen clock assumption"
  t0 = Time.parse("2026-01-01T00:00:00Z") or stop "t"
  clock = Clock.fixed(t0)
  assert clock.now == t0
end
"#;
    let cfile = write_main(&dir, clock_src)?;
    let plain = run_mo(&["test", cfile.to_str().ok_or("utf8")?])?;
    assert!(plain.status.success());

    let clock_chaos = run_mo(&[
        "test",
        "--chaos",
        "--seed",
        "1",
        "--chaos-runs",
        "4",
        "--sim-rate",
        "100",
        cfile.to_str().ok_or("utf8")?,
    ])?;
    let cstdout = String::from_utf8_lossy(&clock_chaos.stdout);
    assert!(
        !clock_chaos.status.success(),
        "clock jump chaos should catch frozen clock assumption: {cstdout}"
    );
    assert!(
        cstdout.contains("Clock.jump"),
        "expected shrunk Clock.jump fault: {cstdout}"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn parallel_sim_runs_match_serial_lowest_failing_seed_deterministically()
-> Result<(), Box<dyn Error>> {
    let dir = temp_dir("parallel-sim-det")?;
    let src = r#"module Main
use Process

test "parallel seed scan finds exact lowest failing seed"
  procs = Processes.simulated(1)
  (reply_pid, reply_box) = Processes.open_mailbox[Int](procs, 16) or stop "mb"
  w1 = Process.spawn[Unit](procs, fn(_inbox)
    case reply_pid.send(1)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "w1"
  w2 = Process.spawn[Unit](procs, fn(_inbox)
    case reply_pid.send(2)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "w2"
  first = reply_box.receive(5.seconds) or stop "r1"
  second = reply_box.receive(5.seconds) or stop "r2"
  assert first == 1
  assert second == 2
  _ = w1
  _ = w2
  reply_box.close
end
"#;
    let file = write_main(&dir, src)?;
    let path_str = file.to_str().ok_or("utf8")?;
    let serial = run_mo(&[
        "test",
        "--sim",
        "--seed",
        "1",
        "--sim-runs",
        "32",
        "--jobs",
        "1",
        path_str,
    ])?;
    let parallel = run_mo(&[
        "test",
        "--sim",
        "--seed",
        "1",
        "--sim-runs",
        "32",
        "--jobs",
        "4",
        path_str,
    ])?;
    assert!(!serial.status.success());
    assert!(!parallel.status.success());
    let s_out = String::from_utf8_lossy(&serial.stdout);
    let p_out = String::from_utf8_lossy(&parallel.stdout);
    let s_sim = s_out
        .lines()
        .find(|l| l.contains("sim seed "))
        .ok_or("serial sim line")?;
    let p_sim = p_out
        .lines()
        .find(|l| l.contains("sim seed "))
        .ok_or("parallel sim line")?;
    assert_eq!(
        s_sim, p_sim,
        "parallel --jobs 4 must report exact same lowest failing seed and shrunk faults as --jobs 1"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

fn extract_chaos_seed(stdout: &str) -> Option<u64> {
    let idx = stdout.find("chaos seed ")?;
    let rest = &stdout[idx + "chaos seed ".len()..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<u64>().ok()
}

#[test]
fn promise_chaos_catches_shrinks_and_protects_promise_oracle() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("promise-chaos")?;

    let buggy_src = r#"module Main

fn save_unchecked(files: Files, body: Text) : Text
  promise "saved content matches returned body"
    files.read_text("out.txt") == Ok(result)
  end

  files.write_text("out.txt", body) or stop "write failed"
  body
end
"#;
    let buggy_file = write_main(&dir, buggy_src)?;
    let buggy_path = buggy_file.to_str().ok_or("utf8")?;

    let plain = run_mo(&["test", "--calls", "10", buggy_path])?;
    assert!(
        plain.status.success(),
        "plain mo test must pass without chaos: stdout={} stderr={}",
        String::from_utf8_lossy(&plain.stdout),
        String::from_utf8_lossy(&plain.stderr)
    );

    let chaos_run = run_mo(&[
        "test",
        "--chaos",
        "--chaos-runs",
        "24",
        "--calls",
        "12",
        buggy_path,
    ])?;
    assert!(
        !chaos_run.status.success(),
        "promise --chaos must catch unchecked Files.write_text failure"
    );
    let out_text = String::from_utf8_lossy(&chaos_run.stdout);
    assert!(
        out_text.contains("minimal chaos faults (1 of ")
            && out_text.contains("Files.write_text")
            && out_text.contains("reproduce: mo test --chaos --seed "),
        "expected shrunk Files.write_text fault and reproduce line, got: {out_text}"
    );
    let seed = extract_chaos_seed(&out_text).ok_or("missing chaos seed")?;
    let repro1 = run_mo(&[
        "test",
        "--chaos",
        "--seed",
        &seed.to_string(),
        "--calls",
        "12",
        buggy_path,
    ])?;
    let repro2 = run_mo(&[
        "test",
        "--chaos",
        "--seed",
        &seed.to_string(),
        "--calls",
        "12",
        buggy_path,
    ])?;
    assert!(!repro1.status.success());
    assert_eq!(repro1.stdout, repro2.stdout);
    assert_eq!(repro1.stderr, repro2.stderr);

    let json_run = run_mo(&[
        "test",
        "--json",
        "--chaos",
        "--seed",
        &seed.to_string(),
        "--calls",
        "12",
        buggy_path,
    ])?;
    assert!(!json_run.status.success());
    let json_text = String::from_utf8_lossy(&json_run.stdout);
    assert!(
        json_text.contains("\"chaos\":\"chaos seed "),
        "json result must embed chaos note: {json_text}"
    );

    let safe_src = r#"module Main

fn clamp_non_neg(n: Int) : Int
  promise "zero maps to zero"
    n == 0 implies result == 0
  end

  if n < 0
    0
  else
    n
  end
end

fn save_checked(files: Files, body: Text) : Result(Text, FileError)
  promise "when save succeeds the promise oracle can read it cleanly"
    case result
      Ok(v): files.read_text("out.txt") == Ok(v)
      Error(_): true
    end
  end

  case files.write_text("out.txt", body)
    Ok(_): Ok(body)
    Error(e): Error(e)
  end
end
"#;
    let safe_file = write_main(&dir, safe_src)?;
    let safe_path = safe_file.to_str().ok_or("utf8")?;
    let safe_run = run_mo(&[
        "test",
        "--chaos",
        "--chaos-runs",
        "24",
        "--sim-rate",
        "50",
        "--calls",
        "20",
        "--receipt",
        safe_path,
    ])?;
    let safe_stdout = String::from_utf8_lossy(&safe_run.stdout);
    assert!(
        safe_run.status.success(),
        "resilient promise must pass under --chaos without faulting oracle: stdout={safe_stdout} stderr={}",
        String::from_utf8_lossy(&safe_run.stderr)
    );
    assert!(
        safe_stdout.contains("chaos: seed=1 runs=480 ") && !safe_stdout.contains("faults=0"),
        "expected exactly 20*24=480 chaos runs (pure promise excluded) with injected faults: {safe_stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn promise_sim_chaos_combines_scheduler_and_host_faults_deterministically()
-> Result<(), Box<dyn Error>> {
    let dir = temp_dir("promise-sim-chaos")?;
    let src = r#"module Main
use Process

fn compute_and_persist(procs: Processes, files: Files, tag: Text) : Text
  promise "persisted tag is readable"
    files.read_text("tag.txt") == Ok(result)
  end

  (tx, rx) = Processes.open_mailbox[Text](procs, 4) or stop "open"
  _ = Process.spawn[Unit](procs, fn(_in)
    case tx.send(tag)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn"
  received = rx.receive(5.seconds) or stop "recv"
  rx.close
  files.write_text("tag.txt", received) or stop "write failed"
  received
end
"#;
    let file = write_main(&dir, src)?;
    let path_str = file.to_str().ok_or("utf8")?;

    let search = run_mo(&[
        "test",
        "--sim",
        "--chaos",
        "--sim-runs",
        "24",
        "--calls",
        "12",
        path_str,
    ])?;
    assert!(
        !search.status.success(),
        "combined --sim --chaos promise must catch host fault"
    );
    let search_out = String::from_utf8_lossy(&search.stdout);
    assert!(
        search_out.contains("Files.write_text")
            && search_out.contains("reproduce: mo test --sim --chaos --seed "),
        "expected combined sim+chaos report and reproduce line, got: {search_out}"
    );
    let seed = extract_chaos_seed(&search_out).ok_or("missing seed")?;
    let repro1 = run_mo(&[
        "test",
        "--sim",
        "--chaos",
        "--seed",
        &seed.to_string(),
        "--calls",
        "12",
        path_str,
    ])?;
    let repro2 = run_mo(&[
        "test",
        "--sim",
        "--chaos",
        "--seed",
        &seed.to_string(),
        "--calls",
        "12",
        path_str,
    ])?;
    assert!(!repro1.status.success());
    assert_eq!(repro1.stdout, repro2.stdout);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn parallel_promise_seed_fanout_matches_serial_lowest_failing_seed_and_receipt()
-> Result<(), Box<dyn Error>> {
    let dir = temp_dir("promise-parallel-det")?;

    let race_src = r#"module Main
use Process

fn race_pair(procs: Processes, a: Int, b: Int) : List(Int)
  promise "buggy assumption that distinct values arrive in spawn order"
    a == b or result == [a, b]
  end

  (tx, rx) = Processes.open_mailbox[Int](procs, 8) or stop "open"
  _ = Process.spawn[Unit](procs, fn(_in)
    case tx.send(a)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn a"
  _ = Process.spawn[Unit](procs, fn(_in)
    case tx.send(b)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn b"
  x = rx.receive(5.seconds) or stop "r1"
  y = rx.receive(5.seconds) or stop "r2"
  rx.close
  [x, y]
end
"#;
    let race_file = write_main(&dir, race_src)?;
    let race_path = race_file.to_str().ok_or("utf8")?;
    let serial_fail = run_mo(&[
        "test",
        "--sim",
        "--seed",
        "1",
        "--sim-runs",
        "48",
        "--calls",
        "20",
        "--jobs",
        "1",
        race_path,
    ])?;
    let parallel_fail = run_mo(&[
        "test",
        "--sim",
        "--seed",
        "1",
        "--sim-runs",
        "48",
        "--calls",
        "20",
        "--jobs",
        "4",
        race_path,
    ])?;
    assert!(!serial_fail.status.success());
    assert!(!parallel_fail.status.success());
    let s_out = String::from_utf8_lossy(&serial_fail.stdout);
    let p_out = String::from_utf8_lossy(&parallel_fail.stdout);
    let s_sim = s_out
        .lines()
        .find(|l| l.contains("sim seed "))
        .ok_or("serial promise sim line")?;
    let p_sim = p_out
        .lines()
        .find(|l| l.contains("sim seed "))
        .ok_or("parallel promise sim line")?;
    assert_eq!(
        s_sim, p_sim,
        "parallel --jobs 4 promise scan must match --jobs 1 lowest failing seed"
    );

    let chaos_pass_src = r#"module Main

fn save_resilient(files: Files, body: Text) : Result(Text, FileError)
  promise "saved content matches returned body when Ok"
    case result
      Ok(v): files.read_text("p.txt") == Ok(v)
      Error(_): true
    end
  end

  case files.write_text("p.txt", body)
    Ok(_): Ok(body)
    Error(e): Error(e)
  end
end
"#;
    let pass_file = write_main(&dir, chaos_pass_src)?;
    let pass_path = pass_file.to_str().ok_or("utf8")?;
    let serial_pass = run_mo(&[
        "test",
        "--chaos",
        "--seed",
        "1",
        "--chaos-runs",
        "40",
        "--sim-rate",
        "50",
        "--calls",
        "15",
        "--jobs",
        "1",
        "--receipt",
        pass_path,
    ])?;
    let parallel_pass = run_mo(&[
        "test",
        "--chaos",
        "--seed",
        "1",
        "--chaos-runs",
        "40",
        "--sim-rate",
        "50",
        "--calls",
        "15",
        "--jobs",
        "4",
        "--receipt",
        pass_path,
    ])?;
    assert!(serial_pass.status.success());
    assert!(parallel_pass.status.success());
    let s_pass_out = String::from_utf8_lossy(&serial_pass.stdout);
    let p_pass_out = String::from_utf8_lossy(&parallel_pass.stdout);
    let s_chaos = s_pass_out
        .lines()
        .find(|l| l.starts_with("chaos: "))
        .ok_or("serial chaos receipt line")?;
    let p_chaos = p_pass_out
        .lines()
        .find(|l| l.starts_with("chaos: "))
        .ok_or("parallel chaos receipt line")?;
    assert_eq!(
        s_chaos, p_chaos,
        "parallel --jobs 4 promise chaos receipt must exactly match --jobs 1"
    );
    assert!(
        p_chaos.contains("runs=600 "),
        "expected exactly 15*40=600 runs, got: {p_chaos}"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
