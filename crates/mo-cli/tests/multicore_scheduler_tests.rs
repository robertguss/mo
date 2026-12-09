#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mo-mc-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

const SCALE_SOURCE: &str = r##"module ScaleBench

use Process

struct Job
  reply: Pid(Int)
  work: Int
  offset: Int
end

fn burn(n: Int) : Int
  var acc = 0
  for i in 0..n
    acc = acc + ((i * 7 + 3) % 97)
  end
  acc
end

fn worker(inbox: Mailbox(Job)) : Unit
  case inbox.receive(10.seconds)
    Ok(job):
      subtotal = burn(job.work) + job.offset
      case job.reply.send(subtotal)
        Ok(_): Unit
        Error(_): stop("send failed")
      end
    Error(_): stop("worker receive failed")
  end
end

fn main(console: Console, procs: Processes) : Unit
  (reply_pid, reply_box) = case Processes.open_mailbox[Int](procs, 32)
    Ok(pair): pair
    Error(_): stop("open_mailbox failed")
  end
  workers = 8
  work = 120_000
  for w in 0..workers
    pid = case Process.spawn[Job](procs, fn(inbox) worker(inbox) end)
      Ok(p): p
      Error(_): stop("spawn failed")
    end
    case pid.send(Job(reply: reply_pid, work: work, offset: w))
      Ok(_): Unit
      Error(_): stop("job send failed")
    end
  end
  var total = 0
  for _ in 0..workers
    case reply_box.receive(10.seconds)
      Ok(v): total = total + v
      Error(_): stop("receive failed")
    end
  end
  console.print("#{total}")
end
"##;

const STRESS_SOURCE: &str = r#"module MulticoreStress

use Process
use Supervisor

struct BackpressureMsg
  seq: Int
  reply: Pid(Int)
end

struct SupCtx
  notify: Pid(Text)
end

enum WorkerCmd
  Crash
  Ping(reply: Pid(Text))
end

fn main(console: Console, procs: Processes, clock: Clock) : Unit
  (mon_pid, mon_box) = Processes.open_mailbox[Int](procs, 32) or stop "open mon"
  w_normal = Process.spawn[Int](
    procs,
    fn(inbox)
      case inbox.receive(5.seconds)
        Ok(x):
          _ = x
          Unit
        Error(_): Unit
      end
    end
  ) or stop "spawn normal"
  mon_ref = Process.monitor(procs, mon_box, w_normal) or stop "monitor normal"
  case w_normal.send(1)
    Ok(_): Unit
    Error(_): stop "send normal"
  end
  normal_down = case mon_box.receive_signal(5.seconds)
    Ok(Process.Down(monitor: m, reason: Process.Normal)): m == mon_ref
    else: false
  end
  assert normal_down

  w_crash = Process.spawn[Int](
    procs,
    fn(inbox)
      case inbox.receive(5.seconds)
        Ok(_): stop "boom"
        Error(_): Unit
      end
    end
  ) or stop "spawn crash"
  mon_crash = Process.monitor(procs, mon_box, w_crash) or stop "monitor crash"
  case w_crash.send(1)
    Ok(_): Unit
    Error(_): stop "send crash"
  end
  crash_down = case mon_box.receive_signal(5.seconds)
    Ok(Process.Down(monitor: m, reason: Process.Stopped(reason: _))): m == mon_crash
    else: false
  end
  assert crash_down

  (trap_pid, trap_box) = Processes.open_mailbox[Int](procs, 32) or stop "open trap"
  _ = trap_box.trap_exits(true) or stop "trap_exits"
  w_linked = Process.spawn_linked[Int](
    procs,
    fn(inbox)
      case inbox.receive(5.seconds)
        Ok(_): stop "linked_boom"
        Error(_): Unit
      end
    end
  ) or stop "spawn_linked"
  case w_linked.send(1)
    Ok(_): Unit
    Error(_): stop "send linked"
  end
  got_exit = case trap_box.receive_signal(5.seconds)
    Ok(Process.Exit(from: from_id, reason: Process.Stopped(reason: _))): from_id == w_linked.id
    else: false
  end
  assert got_exit
  _ = trap_box.trap_exits(false) or stop "untrap"

  (grace_reply, grace_box) = Processes.open_mailbox[Text](procs, 8) or stop "open grace"
  w_grace = Process.spawn[Pid(Text)](
    procs,
    fn(inbox)
      _ = inbox.trap_exits(true) or stop "child trap"
      reply = case inbox.receive(5.seconds)
        Ok(r): r
        Error(_): stop "grace recv"
      end
      case inbox.receive_signal(5.seconds)
        Ok(Process.Exit(from: _, reason: _)):
          case reply.send("cleaned")
            Ok(_): Unit
            Error(_): Unit
          end
        else: Unit
      end
    end
  ) or stop "spawn grace"
  case w_grace.send(grace_reply)
    Ok(_): Unit
    Error(_): stop "send grace"
  end
  clock.sleep(10.milliseconds)
  case Process.stop_process(procs, w_grace, 2.seconds)
    Ok(_): Unit
    Error(_): stop "stop_process grace"
  end
  grace_msg = case grace_box.receive(2.seconds)
    Ok(t): t
    Error(_): "missing"
  end
  assert grace_msg == "cleaned"

  oom_opts = Process.SpawnOptions(mailbox_capacity: 4, max_heap_bytes: 16384)
  w_oom = procs.spawn[Int](
    oom_opts,
    fn(inbox)
      case inbox.receive(5.seconds)
        Ok(_):
          var xs: List(Int) = []
          for i in 0..50_000
            xs = xs.append(i)
          end
          _ = xs.size
          Unit
        Error(_): Unit
      end
    end
  ) or stop "spawn oom"
  mon_oom = Process.monitor(procs, mon_box, w_oom) or stop "monitor oom"
  case w_oom.send(1)
    Ok(_): Unit
    Error(_): stop "send oom"
  end
  oom_down = case mon_box.receive_signal(5.seconds)
    Ok(Process.Down(monitor: m, reason: Process.OutOfMemory)): m == mon_oom
    else: false
  end
  assert oom_down

  bp_opts = Process.SpawnOptions(mailbox_capacity: 1, max_heap_bytes: 4_000_000)
  (bp_reply, bp_box) = Processes.open_mailbox[Int](procs, 64) or stop "open bp"
  bp_sink = procs.spawn[BackpressureMsg](
    bp_opts,
    fn(inbox)
      var count = 0
      while count < 24
        case inbox.receive(5.seconds)
          Ok(m):
            case m.reply.send(m.seq)
              Ok(_): Unit
              Error(_): Unit
            end
            count = count + 1
          Error(_): count = 24
        end
      end
    end
  ) or stop "spawn bp_sink"
  for s in 0..4
    sender = Process.spawn[(Pid(BackpressureMsg), Pid(Int), Int)](
      procs,
      fn(inbox)
        case inbox.receive(5.seconds)
          Ok((target, rep, base)):
            for k in 0..6
              case target.send_wait(BackpressureMsg(seq: base + k, reply: rep), 5.seconds)
                Ok(_): Unit
                Error(_): stop "send_wait failed"
              end
            end
          Error(_): Unit
        end
      end
    ) or stop "spawn bp sender"
    case sender.send((bp_sink, bp_reply, s * 6))
      Ok(_): Unit
      Error(_): stop "start bp sender"
    end
  end
  var bp_sum = 0
  for _ in 0..24
    case bp_box.receive(5.seconds)
      Ok(v): bp_sum = bp_sum + v
      Error(_): stop "bp receive failed"
    end
  end
  assert bp_sum == 276

  (sup_notify, sup_notify_box) = Processes.open_mailbox[Text](procs, 16) or stop "open sup"
  (sup_pid_reply, sup_pid_box) = Processes.open_mailbox[Pid(WorkerCmd)](procs, 16) or stop "open sp"
  child_spec = Supervisor.child[SupCtx](
    "worker",
    Supervisor.Permanent,
    500.milliseconds,
    fn(p, ctx)
      w = Process.spawn[WorkerCmd](
        p,
        fn(inbox)
          var running = true
          while running
            case inbox.receive(5.seconds)
              Ok(Crash): stop "worker crash"
              Ok(Ping(reply: r)):
                case r.send("alive")
                  Ok(_): Unit
                  Error(_): Unit
                end
              Error(_): running = false
            end
          end
        end
      ) or return Error(Process.InvalidOptions)
      case ctx.notify.send("started")
        Ok(_): Unit
        Error(_): Unit
      end
      Ok(w.id)
    end
  )
  sup_cfg = Supervisor.spec[SupCtx](Supervisor.OneForOne, 5, 5.seconds, [child_spec])
  sup = Supervisor.start[SupCtx](procs, SupCtx(notify: sup_notify), sup_cfg) or stop "start sup"
  first_start = sup_notify_box.receive(5.seconds) or stop "first start"
  assert first_start == "started"
  (which_reply, which_box) = Processes.open_mailbox[List((Text, Option(ProcessId)))](procs, 4) or stop "open which"
  case sup.send(Supervisor.WhichChildren(reply: which_reply))
    Ok(_): Unit
    Error(_): stop "send which"
  end
  children = which_box.receive(5.seconds) or stop "recv which"
  first_id = case children.get(0)
    Some((_, Some(id))): id
    else: stop "missing child id"
  end
  case procs.stop_process(first_id, 0.seconds)
    Ok(_): Unit
    Error(_): stop "kill supervised child"
  end
  restarted = sup_notify_box.receive(5.seconds) or stop "restarted"
  assert restarted == "started"
  case sup.send(Supervisor.Shutdown)
    Ok(_): Unit
    Error(_): stop "shutdown sup"
  end
  _ = mon_pid
  _ = trap_pid
  _ = sup_pid_reply
  _ = sup_pid_box
  console.print("stress-ok")
end
"#;

fn scale_source() -> String {
    let work = if cfg!(debug_assertions) {
        120_000
    } else {
        2_000_000
    };
    SCALE_SOURCE.replace("120_000", &work.to_string())
}

const VOPR_SOURCE: &str = r#"module VoprCheck

use Process

test "simulated processes stay byte-identical across runs"
  procs = Processes.simulated(12345)
  (rep, box) = Processes.open_mailbox[Int](procs, 16) or stop "open"
  for i in 0..4
    w = Process.spawn[(Pid(Int), Int)](
      procs,
      fn(inbox)
        case inbox.receive(5.seconds)
          Ok((r, v)):
            case r.send(v * 10)
              Ok(_): Unit
              Error(_): Unit
            end
          Error(_): Unit
        end
      end
    ) or stop "spawn"
    case w.send((rep, i + 1))
      Ok(_): Unit
      Error(_): stop "send"
    end
  end
  var sum = 0
  for _ in 0..4
    v = box.receive(5.seconds) or stop "recv"
    sum = sum + v
  end
  assert sum == 100
end
"#;

#[test]
fn multicore_cli_flag_validation_and_scaling() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("scale")?;
    let src = dir.join("scale-bench.mo");
    let bc = dir.join("scale-bench.bc");
    fs::write(&src, scale_source())?;

    for bad in ["0", "-1", "65", "abc"] {
        let out = Command::new(mo_bin())
            .args(["run", "--schedulers", bad, src.to_str().unwrap_or("")])
            .output()?;
        assert_eq!(out.status.code(), Some(2), "bad --schedulers {bad}");
    }
    let bad_cmd = Command::new(mo_bin())
        .args(["check", "--schedulers", "2", src.to_str().unwrap_or("")])
        .output()?;
    assert_eq!(bad_cmd.status.code(), Some(2));

    let emit = Command::new(mo_bin())
        .args([
            "emit",
            src.to_str().unwrap_or(""),
            "-o",
            bc.to_str().unwrap_or(""),
        ])
        .output()?;
    assert!(
        emit.status.success(),
        "emit failed: {}",
        String::from_utf8_lossy(&emit.stderr)
    );

    let run_once = |sched: usize| -> Result<(String, f64), Box<dyn Error>> {
        let t0 = Instant::now();
        let out = Command::new(mo_bin())
            .args([
                "run",
                "--schedulers",
                &sched.to_string(),
                bc.to_str().unwrap_or(""),
            ])
            .output()?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(
            out.status.success(),
            "run --schedulers {sched} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok((
            String::from_utf8(out.stdout)?.trim().to_string(),
            elapsed_ms,
        ))
    };

    let (expected, _) = run_once(1)?;
    let parallel_workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(4);

    let mut t1 = Vec::new();
    let mut tn = Vec::new();
    for _ in 0..3 {
        let (o1, ms1) = run_once(1)?;
        assert_eq!(o1, expected);
        t1.push(ms1);
        let (on, msn) = run_once(parallel_workers)?;
        assert_eq!(on, expected);
        tn.push(msn);
    }
    t1.sort_by(f64::total_cmp);
    tn.sort_by(f64::total_cmp);
    if parallel_workers >= 2 {
        assert!(
            tn[1] < t1[1],
            "expected --schedulers {parallel_workers} ({:.2}ms) to beat --schedulers 1 ({:.2}ms)",
            tn[1],
            t1[1]
        );
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn multicore_cross_worker_links_monitors_trap_exits_stop_backpressure_oom_and_supervisor()
-> Result<(), Box<dyn Error>> {
    let dir = temp_dir("stress")?;
    let src = dir.join("multicore-stress.mo");
    let bc = dir.join("multicore-stress.bc");
    fs::write(&src, STRESS_SOURCE)?;

    let emit = Command::new(mo_bin())
        .args([
            "emit",
            src.to_str().unwrap_or(""),
            "-o",
            bc.to_str().unwrap_or(""),
        ])
        .output()?;
    assert!(
        emit.status.success(),
        "emit failed: {}",
        String::from_utf8_lossy(&emit.stderr)
    );

    let single = Command::new(mo_bin())
        .args(["run", "--schedulers", "1", bc.to_str().unwrap_or("")])
        .output()?;
    assert!(
        single.status.success(),
        "single failed: {}",
        String::from_utf8_lossy(&single.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&single.stdout).trim(), "stress-ok");

    for run_idx in 0..5 {
        let multi = Command::new(mo_bin())
            .args(["run", "--schedulers", "4", bc.to_str().unwrap_or("")])
            .output()?;
        assert!(
            multi.status.success(),
            "multi run {run_idx} failed: {}",
            String::from_utf8_lossy(&multi.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&multi.stdout).trim(), "stress-ok");
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn vopr_sim_determinism_unaffected_by_multicore() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("vopr")?;
    let src = dir.join("vopr-check.mo");
    fs::write(&src, VOPR_SOURCE)?;

    let run1 = Command::new(mo_bin())
        .args([
            "test",
            "--sim",
            "--seed",
            "12345",
            src.to_str().unwrap_or(""),
        ])
        .output()?;
    let run2 = Command::new(mo_bin())
        .args([
            "test",
            "--sim",
            "--seed",
            "12345",
            src.to_str().unwrap_or(""),
        ])
        .output()?;

    assert!(
        run1.status.success(),
        "vopr run 1 failed: {}",
        String::from_utf8_lossy(&run1.stderr)
    );
    assert_eq!(run1.status.code(), run2.status.code());
    assert_eq!(run1.stdout, run2.stdout);
    assert_eq!(run1.stderr, run2.stderr);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

const SANDBOX_JSON_CONSOLE_SOURCE: &str = r#"module SandboxConsole

use Process

struct PrintJob
  reply: Pid(Int)
  idx: Int
end

fn main(console: Console, procs: Processes) : Unit
  (done_pid, done_box) = Processes.open_mailbox[Int](procs, 8) or stop "open"
  for i in 0..4
    w = Process.spawn[PrintJob](procs, fn(inbox)
      case inbox.receive(5.seconds)
        Ok(job):
          console.print("child-#{job.idx}")
          _ = console.read_line
          case job.reply.send(job.idx)
            Ok(_): Unit
            Error(_): Unit
          end
        Error(_): Unit
      end
    end) or stop "spawn"
    case w.send(PrintJob(reply: done_pid, idx: i))
      Ok(_): Unit
      Error(_): stop "send"
    end
  end
  var count = 0
  for _ in 0..4
    _ = done_box.receive(5.seconds) or stop "recv"
    count = count + 1
  end
  console.print("done=#{count}")
end
"#;

const SANDBOX_TIMEOUT_SPIN_SOURCE: &str = r#"module SandboxSpin

use Process

fn main(procs: Processes, clock: Clock) : Unit
  for _ in 0..4
    _ = Process.spawn[Int](
      procs,
      fn(_inbox)
        var x = 0
        while x >= 0
          x = (x + 1) % 100000
        end
      end
    ) or stop "spawn"
  end
  clock.sleep(30.seconds)
end
"#;

#[test]
fn multicore_sandbox_json_captures_child_console_and_forwards_schedulers()
-> Result<(), Box<dyn Error>> {
    let dir = temp_dir("sandbox-json")?;
    let src = dir.join("sandbox-console.mo");
    fs::write(&src, SANDBOX_JSON_CONSOLE_SOURCE)?;

    let out = Command::new(mo_bin())
        .args([
            "run",
            "--sandbox",
            "--json",
            "--schedulers",
            "4",
            src.to_str().unwrap_or(""),
        ])
        .output()?;
    let stdout = String::from_utf8(out.stdout)?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "sandbox --json failed: stdout={stdout}\nstderr={stderr}"
    );
    let trimmed = stdout.trim();
    assert!(
        trimmed.starts_with('{') && trimmed.ends_with('}'),
        "expected pure JSON output without leaked child stdout, got: {trimmed}"
    );
    assert!(
        trimmed.contains("done=4") && trimmed.contains("child-0") && trimmed.contains("child-3"),
        "expected captured child console output inside JSON report, got: {trimmed}"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn multicore_sandbox_timeout_stops_spinning_children_on_worker_zero() -> Result<(), Box<dyn Error>>
{
    let dir = temp_dir("sandbox-timeout")?;
    let src = dir.join("sandbox-spin.mo");
    fs::write(&src, SANDBOX_TIMEOUT_SPIN_SOURCE)?;

    let t0 = Instant::now();
    let out = Command::new(mo_bin())
        .args([
            "run",
            "--sandbox",
            "--timeout",
            "1",
            "--schedulers",
            "2",
            src.to_str().unwrap_or(""),
        ])
        .output()?;
    let elapsed = t0.elapsed();
    assert!(
        !out.status.success(),
        "expected timeout failure for spinning children"
    );
    assert!(
        elapsed.as_secs() < 10,
        "expected sandbox --timeout 1 to stop promptly, took {elapsed:?}"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
