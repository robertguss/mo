#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn temp_program(tag: &str, src: &str) -> Result<(PathBuf, PathBuf), Box<dyn Error>> {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mo-vopr-test-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let path = dir.join("main.mo");
    fs::write(&path, src)?;
    Ok((dir, path))
}

fn extract_repro_seed(stdout: &str) -> Option<u64> {
    let idx = stdout.find("sim seed ")?;
    let rest = &stdout[idx + "sim seed ".len()..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<u64>().ok()
}

#[test]
fn vopr_same_seed_produces_byte_identical_output_and_trace() -> Result<(), Box<dyn Error>> {
    let src = r#"module Main
use Process

enum Msg
  Push(id: Int)
  Read(reply: Pid(List(Int)))
end

test "cross-sender order race"
  processes = Processes.simulated(1)
  worker = Process.spawn[Msg](processes, fn(inbox)
    var seen: List(Int) = []
    var open = true
    while open
      case inbox.receive(5.seconds)
        Ok(Push(id: x)):
          seen = seen.append(x)
        Ok(Read(reply: r)):
          case r.send(seen)
            Ok(_): Unit
            Error(_): Unit
          end
          open = false
        else:
          open = false
      end
    end
  end) or stop "spawn worker"

  (done_pid, done_inbox) = Processes.open_mailbox[Int](processes, 4) or stop "open"
  _ = Process.spawn[Unit](processes, fn(_in)
    case worker.send(Push(id: 1))
      Ok(_): Unit
      Error(_): Unit
    end
    case done_pid.send(1)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn a"
  _ = Process.spawn[Unit](processes, fn(_in)
    case worker.send(Push(id: 2))
      Ok(_): Unit
      Error(_): Unit
    end
    case done_pid.send(2)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn b"

  _ = done_inbox.receive(5.seconds) or stop "d1"
  _ = done_inbox.receive(5.seconds) or stop "d2"
  done_inbox.close
  order = Process.ask(processes, worker, 5.seconds, fn(r) Read(reply: r) end) or stop "read"
  assert order == [1, 2]
end
"#;
    let (dir, path) = temp_program("race", src)?;
    let search = Command::new(mo_bin())
        .args(["test", "--sim", "--sim-runs", "32"])
        .arg(&path)
        .output()?;
    assert!(
        !search.status.success(),
        "VOPR must catch planted cross-sender race; stdout={} stderr={}",
        String::from_utf8_lossy(&search.stdout),
        String::from_utf8_lossy(&search.stderr)
    );
    let search_out = String::from_utf8(search.stdout)?;
    assert!(
        search_out.contains("minimal faults ("),
        "missing shrunk fault report: {search_out}; stderr={}",
        String::from_utf8_lossy(&search.stderr)
    );
    assert!(search_out.contains("trace:"), "missing trace: {search_out}");
    assert!(
        search_out.contains("reproduce: mo test --sim --seed "),
        "missing reproduce command: {search_out}"
    );
    let seed = extract_repro_seed(&search_out).ok_or("missing sim seed in output")?;

    let run1 = Command::new(mo_bin())
        .args(["test", "--sim", "--seed", &seed.to_string()])
        .arg(&path)
        .output()?;
    let run2 = Command::new(mo_bin())
        .args(["test", "--sim", "--seed", &seed.to_string()])
        .arg(&path)
        .output()?;
    assert!(!run1.status.success());
    assert!(!run2.status.success());
    assert_eq!(run1.stdout, run2.stdout);
    assert_eq!(run1.stderr, run2.stderr);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn vopr_catches_and_shrinks_non_idempotent_duplicate_bug() -> Result<(), Box<dyn Error>> {
    let buggy_src = r#"module Main
use Process

enum LedgerMsg
  Credit(req_id: Int, amount: Int)
  Balance(reply: Pid(Int))
end

test "non-idempotent ledger fails under duplicates"
  processes = Processes.simulated(1)
  ledger = Process.spawn[LedgerMsg](processes, fn(inbox)
    var balance = 0
    var open = true
    while open
      case inbox.receive(5.seconds)
        Ok(Credit(req_id: _, amount: amt)):
          balance += amt
        Ok(Balance(reply: r)):
          case r.send(balance)
            Ok(_): Unit
            Error(_): Unit
          end
          open = false
        else:
          open = false
      end
    end
  end) or stop "spawn ledger"

  var i = 1
  while i <= 10
    assert ledger.send(Credit(req_id: i, amount: 10)) == Ok(Unit)
    i += 1
  end
  total = Process.ask(processes, ledger, 5.seconds, fn(r) Balance(reply: r) end) or stop "bal"
  assert total == 100
end
"#;
    let (buggy_dir, buggy_path) = temp_program("dup-buggy", buggy_src)?;
    let out = Command::new(mo_bin())
        .args(["test", "--sim", "--sim-duplicates", "--sim-runs", "32"])
        .arg(&buggy_path)
        .output()?;
    assert!(
        !out.status.success(),
        "VOPR --sim-duplicates must catch double-credit bug; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout)?;
    assert!(
        stdout.contains("duplicate("),
        "expected shrunk duplicate fault in output: {stdout}"
    );
    assert!(
        stdout.contains("minimal faults (1 of "),
        "expected ddmin to shrink duplicate bug to 1 fault: {stdout}"
    );
    assert!(
        stdout.contains("--sim-duplicates"),
        "expected --sim-duplicates in reproduce line: {stdout}"
    );
    let seed = extract_repro_seed(&stdout).ok_or("missing seed")?;
    let repro1 = Command::new(mo_bin())
        .args([
            "test",
            "--sim",
            "--sim-duplicates",
            "--seed",
            &seed.to_string(),
        ])
        .arg(&buggy_path)
        .output()?;
    let repro2 = Command::new(mo_bin())
        .args([
            "test",
            "--sim",
            "--sim-duplicates",
            "--seed",
            &seed.to_string(),
        ])
        .arg(&buggy_path)
        .output()?;
    assert!(!repro1.status.success());
    assert_eq!(repro1.stdout, repro2.stdout);
    let _ = fs::remove_dir_all(&buggy_dir);

    let fixed_src = r#"module Main
use Process

enum LedgerMsg
  Credit(req_id: Int, amount: Int)
  Balance(reply: Pid(Int))
end

test "idempotent ledger passes under duplicates"
  processes = Processes.simulated(1)
  ledger = Process.spawn[LedgerMsg](processes, fn(inbox)
    var balance = 0
    var seen: Set(Int) = Set.empty
    var open = true
    while open
      case inbox.receive(5.seconds)
        Ok(Credit(req_id: id, amount: amt)):
          if not seen.has?(id)
            seen = seen.add(id)
            balance += amt
          end
        Ok(Balance(reply: r)):
          case r.send(balance)
            Ok(_): Unit
            Error(_): Unit
          end
          open = false
        else:
          open = false
      end
    end
  end) or stop "spawn ledger"

  var i = 1
  while i <= 10
    assert ledger.send(Credit(req_id: i, amount: 10)) == Ok(Unit)
    i += 1
  end
  total = Process.ask(processes, ledger, 5.seconds, fn(r) Balance(reply: r) end) or stop "bal"
  assert total == 100
end
"#;
    let (fixed_dir, fixed_path) = temp_program("dup-fixed", fixed_src)?;
    let fixed_out = Command::new(mo_bin())
        .args(["test", "--sim", "--sim-duplicates", "--sim-runs", "32"])
        .arg(&fixed_path)
        .output()?;
    assert!(
        fixed_out.status.success(),
        "idempotent ledger should pass under --sim-duplicates; stdout={} stderr={}",
        String::from_utf8_lossy(&fixed_out.stdout),
        String::from_utf8_lossy(&fixed_out.stderr)
    );
    let _ = fs::remove_dir_all(&fixed_dir);
    Ok(())
}

#[test]
fn vopr_supervised_crash_injection_catches_unhandled_crash_and_passes_recovery()
-> Result<(), Box<dyn Error>> {
    let fragile_src = r#"module Main
use Process
use Supervisor

enum Echo
  Ping(n: Int, reply: Pid(Int))
end

fn start_echo(procs: Processes, reg_pid: Pid(Pid(Echo))) : Result(ProcessId, Process.SpawnError)
  pid = try Process.spawn_linked[Echo](procs, fn(inbox)
    var open = true
    while open
      case inbox.receive(5.seconds)
        Ok(Ping(n: n, reply: r)):
          case r.send(n + 1)
            Ok(_): Unit
            Error(_): Unit
          end
        else:
          open = false
      end
    end
  end)
  case reg_pid.send(pid)
    Ok(_): Unit
    Error(_): Unit
  end
  Ok(pid.id)
end

test "temporary supervised worker fails under crash injection"
  processes = Processes.simulated(1)
  (reg_pid, reg_inbox) = Processes.open_mailbox[Pid(Echo)](processes, 8) or stop "reg"
  sup = Supervisor.start(
    processes,
    reg_pid,
    Supervisor.spec(
      Supervisor.OneForOne,
      5,
      5.seconds,
      [Supervisor.child("echo", Supervisor.Temporary, 1.second, start_echo)]
    )
  ) or stop "start sup"
  worker = reg_inbox.receive(5.seconds) or stop "reg recv"
  var i = 0
  while i < 12
    n = i
    got = Process.ask(processes, worker, 5.seconds, fn(r) Ping(n: n, reply: r) end) or stop "ask"
    assert got == n + 1
    i += 1
  end
  case sup.send(Supervisor.Shutdown)
    Ok(_): Unit
    Error(_): Unit
  end
  reg_inbox.close
end
"#;
    let (fragile_dir, fragile_path) = temp_program("crash-fragile", fragile_src)?;
    let out = Command::new(mo_bin())
        .args(["test", "--sim", "--sim-crashes", "--sim-runs", "32"])
        .arg(&fragile_path)
        .output()?;
    assert!(
        !out.status.success(),
        "VOPR --sim-crashes must catch unhandled crash on supervised worker; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout)?;
    assert!(
        stdout.contains("crash("),
        "expected shrunk crash fault in output: {stdout}; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seed = extract_repro_seed(&stdout).ok_or("missing seed")?;
    let repro = Command::new(mo_bin())
        .args([
            "test",
            "--sim",
            "--sim-crashes",
            "--seed",
            &seed.to_string(),
        ])
        .arg(&fragile_path)
        .output()?;
    assert!(!repro.status.success());
    let _ = fs::remove_dir_all(&fragile_dir);

    let resilient_src = r#"module Main
use Process
use Supervisor

enum Echo
  Ping(n: Int, reply: Pid(Int))
end

fn start_echo(procs: Processes, reg_pid: Pid(Pid(Echo))) : Result(ProcessId, Process.SpawnError)
  pid = try Process.spawn_linked[Echo](procs, fn(inbox)
    var open = true
    while open
      case inbox.receive(5.seconds)
        Ok(Ping(n: n, reply: r)):
          case r.send(n + 1)
            Ok(_): Unit
            Error(_): Unit
          end
        else:
          open = false
      end
    end
  end)
  case reg_pid.send(pid)
    Ok(_): Unit
    Error(_): Unit
  end
  Ok(pid.id)
end

test "permanent supervisor restarts after simulated crash"
  processes = Processes.simulated(1)
  (reg_pid, reg_inbox) = Processes.open_mailbox[Pid(Echo)](processes, 32) or stop "reg"
  sup = Supervisor.start(
    processes,
    reg_pid,
    Supervisor.spec(
      Supervisor.OneForOne,
      20,
      5.seconds,
      [Supervisor.child("echo", Supervisor.Permanent, 1.second, start_echo)]
    )
  ) or stop "start sup"
  var worker = reg_inbox.receive(5.seconds) or stop "initial worker"
  var i = 0
  while i < 8
    n = i
    case Process.ask(processes, worker, 5.seconds, fn(r) Ping(n: n, reply: r) end)
      Ok(got):
        assert got == n + 1
        i += 1
      Error(Process.WorkerExited(Process.SimulatedCrash)):
        worker = reg_inbox.receive(5.seconds) or stop "restarted worker"
      Error(Process.SendFailed(Process.Dead)):
        worker = reg_inbox.receive(5.seconds) or stop "restarted worker after dead"
      else:
        stop "unexpected ask error"
    end
  end
  case sup.send(Supervisor.Shutdown)
    Ok(_): Unit
    Error(_): Unit
  end
  reg_inbox.close
end
"#;
    let (res_dir, res_path) = temp_program("crash-resilient", resilient_src)?;
    let res_out = Command::new(mo_bin())
        .args(["test", "--sim", "--sim-crashes", "--sim-runs", "16"])
        .arg(&res_path)
        .output()?;
    assert!(
        res_out.status.success(),
        "permanent supervised worker with retry should pass under --sim-crashes; stdout={} stderr={}",
        String::from_utf8_lossy(&res_out.stdout),
        String::from_utf8_lossy(&res_out.stderr)
    );
    let _ = fs::remove_dir_all(&res_dir);
    Ok(())
}

#[test]
fn vopr_virtual_clock_and_per_sender_fifo_with_signals() -> Result<(), Box<dyn Error>> {
    let src = r#"module Main
use Process

enum Tagged
  Item(sender: Int, seq: Int)
end

test "virtual clock skips long sleeps and preserves per-sender FIFO before Down"
  processes = Processes.simulated(1)
  clock = Clock.fixed(Time.from_unix_micros(0) or stop "t0")
  (sink_pid, sink_inbox) = Processes.open_mailbox[Tagged](processes, 128) or stop "sink"
  var s = 0
  var mon_map: Map(Int, Int) = {}
  while s < 4
    sender_id = s
    w = Process.spawn[Unit](processes, fn(_in)
      clock.sleep(10.seconds)
      var seq = 0
      while seq < 10
        assert sink_pid.send(Item(sender: sender_id, seq: seq)) == Ok(Unit)
        seq += 1
      end
    end) or stop "spawn sender"
    _ = Process.monitor(processes, sink_inbox, w) or stop "mon"
    mon_map = mon_map.set(sender_id, 0)
    s += 1
  end

  var downs = 0
  var items = 0
  while downs < 4
    case sink_inbox.receive_signal(60.seconds)
      Ok(Process.Message(Item(sender: sid, seq: seq))):
        expected = mon_map.get(sid) or 0
        assert seq == expected
        mon_map = mon_map.set(sid, expected + 1)
        items += 1
      Ok(Process.Down(monitor: _, reason: reason)):
        assert reason == Process.Normal
        downs += 1
      else:
        stop "unexpected inbox event"
    end
  end
  assert items == 40
  assert mon_map.get(0) == Some(10)
  assert mon_map.get(1) == Some(10)
  assert mon_map.get(2) == Some(10)
  assert mon_map.get(3) == Some(10)
  sink_inbox.close
end
"#;
    let (dir, path) = temp_program("fifo-clock", src)?;
    let started = Instant::now();
    let out = Command::new(mo_bin())
        .args(["test", "--sim", "--sim-runs", "24"])
        .arg(&path)
        .output()?;
    let elapsed = started.elapsed();
    assert!(
        out.status.success(),
        "per-sender FIFO + virtual clock test failed; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        elapsed.as_secs() < 10,
        "24 simulated runs with 10s virtual sleeps took {:?}, expected virtual clock",
        elapsed
    );
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn vopr_promise_with_processes_capability_runs_under_sim() -> Result<(), Box<dyn Error>> {
    let src = r#"module Main
use Task

fn parallel_nonzero(processes: Processes, items: List(Int)) : List(Bool)
  promise "preserves list size across concurrent workers"
    result.size == items.size
  end

  Task.map_bounded(processes, items, 4, fn(x) x != 0 end)
end
"#;
    let (dir, path) = temp_program("promise-sim", src)?;
    let out = Command::new(mo_bin())
        .args(["test", "--sim", "--seed", "7", "--calls", "12"])
        .arg(&path)
        .output()?;
    assert!(
        out.status.success(),
        "promise with Processes failed under --sim; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
