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
    if parallel_workers >= 2 && std::env::var_os("LLVM_PROFILE_FILE").is_none() {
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

const RICH_OPS_SOURCE: &str = r#"module RichOps

use Process

enum CounterMsg
  Add(n: Int, reply: Pid(Int))
  Current(reply: Pid(Int))
end

struct SeedBox
  tag: Text
  pair: (Int, Text)
  nums: List(Int)
  uniq: Set(Int)
  table: Map(Text, Int)
  choice: Option(Int)
end

enum AskMsg
  Echo(v: Int, reply: Pid(Int))
  Slow(reply: Pid(Int))
  Boom(reply: Pid(Int))
end

fn ignore_res[T, E](r: Result(T, E)) : Unit
  case r
    Ok(_): Unit
    Error(_): Unit
  end
end

fn swapped_loop(inbox: Mailbox(Int), reply: Pid(Int)) : Unit
  case inbox.receive(2.seconds)
    Ok(v): ignore_res(reply.send(v + 100))
    Error(_): Unit
  end
end

fn main(
  console: Console,
  procs: Processes,
  clock: Clock,
  files: Files
) : Unit
  seed = SeedBox(
    tag: "mc",
    pair: (3, "ok"),
    nums: [1, 2, 3],
    uniq: Set.empty.add(4).add(5),
    table: {"a": 10},
    choice: Some(7)
  )
  (done_pid, done_box) = Processes.open_mailbox[Int](procs, 16) or stop "open done"
  _ = done_box.len
  narrowed = procs.max_children(32) or stop "max_children"
  my_id = narrowed.self_id
  assert narrowed.alive?(my_id)
  assert not Process.code_upgraded?(narrowed)

  counter = Process.spawn[CounterMsg](
    narrowed,
    fn(inbox)
      var total = 0
      var active = true
      while active
        case inbox.receive(2.seconds)
          Ok(Add(n: n, reply: r)):
            total += n
            ignore_res(r.send(total))
          Ok(Current(reply: r)):
            ignore_res(r.send(total))
          Error(_): active = false
        end
      end
    end
  ) or stop "spawn counter"

  rich_worker = Process.spawn[Int](
    narrowed,
    fn(inbox)
      _ = clock.now
      _ = files.exists?("missing.txt")
      sum = seed.pair.0 + seed.nums.size + seed.uniq.size + (seed.table.get("a") or 0) + (seed.choice or 0)
      _ = Process.ask[CounterMsg, Int](narrowed, counter, 2.seconds, fn(r) Add(n: sum, reply: r) end) or stop "add"
      cur = Process.ask[CounterMsg, Int](narrowed, counter, 2.seconds, fn(r) Current(reply: r) end) or stop "cur"
      case inbox.receive(2.seconds)
        Ok(x): ignore_res(done_pid.send(x + cur))
        Error(_): Unit
      end
    end
  ) or stop "spawn rich"
  assert rich_worker.alive?
  _ = rich_worker.send(1) or stop "send rich"
  rich_res = done_box.receive(5.seconds) or stop "recv rich"
  assert rich_res == 26

  (mon_pid, mon_box) = Processes.open_mailbox[Int](narrowed, 8) or stop "open mon"
  _ = mon_pid
  idle_w = Process.spawn[Int](
    narrowed,
    fn(inbox)
      ignore_res(inbox.receive(2.seconds))
    end
  ) or stop "spawn idle"
  assert Process.link(narrowed, idle_w) == Ok(Unit)
  Process.unlink(narrowed, idle_w)
  mref = Process.monitor(narrowed, mon_box, idle_w) or stop "monitor"
  narrowed.demonitor(mref)
  ignore_res(idle_w.send(0))

  tiny_opts = Process.SpawnOptions(mailbox_capacity: 1, max_heap_bytes: 2_000_000)
  full_w = narrowed.spawn[Int](
    tiny_opts,
    fn(inbox)
      clock.sleep(60.milliseconds)
      ignore_res(inbox.receive(1.seconds))
    end
  ) or stop "spawn full"
  assert full_w.send(1) == Ok(Unit)
  assert full_w.send(2) == Error(Process.Full)
  assert full_w.send_wait(3, 10.milliseconds) == Error(Process.Full)

  (dead_pid, dead_box) = Processes.open_mailbox[Int](narrowed, 2) or stop "open dead"
  dead_box.close
  assert dead_pid.send(1) == Error(Process.Dead)

  (_, timeout_box) = Processes.open_mailbox[Int](narrowed, 2) or stop "open timeout"
  assert timeout_box.receive(5.milliseconds) == Error(Process.TimedOut)

  ask_w = Process.spawn[AskMsg](
    narrowed,
    fn(inbox)
      var running = true
      while running
        case inbox.receive(2.seconds)
          Ok(Echo(v: v, reply: r)): ignore_res(r.send(v * 2))
          Ok(Slow(reply: _)):
            clock.sleep(80.milliseconds)
            Unit
          Ok(Boom(reply: _)):
            stop "ask boom"
          Error(_): running = false
        end
      end
    end
  ) or stop "spawn ask"
  assert Process.ask[AskMsg, Int](narrowed, ask_w, 2.seconds, fn(r) Echo(v: 21, reply: r) end) == Ok(42)
  assert Process.ask[AskMsg, Int](narrowed, ask_w, 15.milliseconds, fn(r) Slow(reply: r) end) == Error(Process.AskTimedOut)
  boom_res = Process.ask[AskMsg, Int](narrowed, ask_w, 2.seconds, fn(r) Boom(reply: r) end)
  assert case boom_res
    Error(Process.WorkerExited(_)): true
    else: false
  end

  swap_w = Process.spawn[Int](
    narrowed,
    fn(inbox)
      case Process.swap[Int, Pid(Int)](inbox, swapped_loop, done_pid)
        Ok(_): Unit
        Error(_): stop "swap failed"
      end
    end
  ) or stop "spawn swap"
  _ = swap_w.send(7) or stop "send swap"
  assert done_box.receive(5.seconds) == Ok(107)

  console.print("rich-ops-ok")
end
"#;

const HTTP_MULTICORE_SOURCE: &str = r#"module HttpMulticore

use HttpServer
use Web
use Websocket

fn ignore_res[T, E](r: Result(T, E)) : Unit
  case r
    Ok(_): Unit
    Error(_): Unit
  end
end

fn recv_all_text(conn: Connection) : Text
  var out = Bytes.empty
  var done = false
  while not done
    case conn.receive(4096)
      Ok(chunk):
        if chunk.size == 0
          done = true
        else
          out = out.concat(chunk)
        end
      Error(_): done = true
    end
  end
  out.decode_utf8 or ""
end

fn handle_stream(ex: HttpServer.Exchange) : Unit
  case ex.start_stream(200, [("Content-Type", "text/plain")])
    Ok(w):
      ignore_res(w.write_chunk("chunk-1-".bytes))
      ignore_res(w.write_chunk("chunk-2".bytes))
      ignore_res(w.finish)
    Error(_): Unit
  end
end

fn main(console: Console, procs: Processes, http: HttpServer, net: Network) : Unit
  router = Web.new[Unit]().get(
    "/hello",
    fn(_c, _ctx) HttpServer.text(200, "world") end
  ).post(
    "/echo",
    fn(_c, ctx) HttpServer.text(200, ctx.request.body_text or "") end
  )

  cfg = HttpServer.with_idle_timeout(
    HttpServer.with_max_body(HttpServer.config("127.0.0.1", 0), 1048576),
    5.seconds
  )
  scoped_http = http.allow_bind("127.0.0.1", 0)
  (port, srv) = HttpServer.start(
    scoped_http,
    procs,
    cfg,
    fn(ex)
      var open = true
      while open
        case ex.request
          Ok(req):
            if req.path == "/stream"
              handle_stream(ex)
              open = false
            else if req.path == "/events"
              case ex.start_sse([])
                Ok(sse):
                  ignore_res(sse.write_event(Some("1"), Some("tick"), "hello-sse"))
                  ignore_res(sse.ping)
                  sse.close
                Error(_): Unit
              end
              open = false
            else if req.path == "/ws"
              case ex.upgrade_ws
                Ok(ws):
                  case ws.receive(2.seconds)
                    Ok(HttpServer.WsText(t)): ignore_res(ws.send_text("echo:#{t}"))
                    else: Unit
                  end
                  case ws.receive(2.seconds)
                    Ok(HttpServer.WsBytes(b)): ignore_res(ws.send_bytes(b))
                    else: Unit
                  end
                  ignore_res(ws.ping("p".bytes))
                  ignore_res(ws.close(1000, "bye"))
                Error(_): Unit
              end
              open = false
            else if req.path == "/buffered-reader"
              case ex.body_reader
                Ok(reader):
                  case HttpServer.read_all_chunks(reader, 2.seconds)
                    Ok(body):
                      txt = body.decode_utf8 or ""
                      ignore_res(HttpServer.respond(ex, HttpServer.text(200, "buf:#{txt}")))
                    Error(_): Unit
                  end
                Error(_): Unit
              end
              open = false
            else
              case HttpServer.respond(ex, Web.handle(router, Unit, req))
                Ok(_): Unit
                Error(_): open = false
              end
            end
          Error(_): open = false
        end
      end
    end
  ) or stop "start http"

  (stream_port, stream_srv) = HttpServer.start(
    scoped_http,
    procs,
    cfg,
    fn(ex)
      case ex.body_reader
        Ok(reader):
          case HttpServer.read_all_chunks(reader, 2.seconds)
            Ok(body):
              txt = body.decode_utf8 or ""
              ignore_res(HttpServer.respond(ex, HttpServer.text(200, "chunked:#{txt}")))
            Error(_): Unit
          end
        Error(_): Unit
      end
    end
  ) or stop "start stream http"

  allowed = net.allow_hosts(["127.0.0.1"])

  c1 = allowed.connect("127.0.0.1", port, 2.seconds) or stop "connect get"
  _ = c1.send(
    "GET /hello HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\nGET /hello HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n".bytes
  ) or stop "write get"
  r1 = recv_all_text(c1)
  assert r1.contains?("world")

  c2 = allowed.connect("127.0.0.1", port, 2.seconds) or stop "connect post"
  _ = c2.send("POST /echo HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 5\r\nConnection: close\r\n\r\nmo-ok".bytes) or stop "write post"
  r2 = recv_all_text(c2)
  assert r2.contains?("mo-ok")

  c2b = allowed.connect("127.0.0.1", port, 2.seconds) or stop "connect buffered"
  _ = c2b.send("POST /buffered-reader HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 4\r\nConnection: close\r\n\r\nread".bytes) or stop "write buffered"
  r2b = recv_all_text(c2b)
  assert r2b.contains?("buf:read")

  c2c = allowed.connect("127.0.0.1", stream_port, 2.seconds) or stop "connect chunked"
  _ = c2c.send(
    "POST /upload HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n-world\r\n0\r\n\r\n".bytes
  ) or stop "write chunked"
  r2c = recv_all_text(c2c)
  assert r2c.contains?("chunked:hello-world")

  c3 = allowed.connect("127.0.0.1", port, 2.seconds) or stop "connect stream"
  _ = c3.send("GET /stream HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n".bytes) or stop "write stream"
  r3 = recv_all_text(c3)
  assert r3.contains?("chunk-1-") and r3.contains?("chunk-2")

  c4 = allowed.connect("127.0.0.1", port, 2.seconds) or stop "connect sse"
  _ = c4.send("GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n".bytes) or stop "write sse"
  r4 = recv_all_text(c4)
  assert r4.contains?("data: hello-sse")

  ws0 = Websocket.connect(allowed, "ws://127.0.0.1:#{port}/ws", 2.seconds) or stop "connect ws"
  _ = ws0.send_text("hi") or stop "send ws text"
  (m1, ws1) = ws0.next or stop "ws next 1"
  assert m1 == Websocket.TextMessage(body: "echo:hi")
  _ = ws1.send_bytes("ab".bytes) or stop "send ws bin"
  (m2, ws2) = ws1.next or stop "ws next 2"
  assert m2 == Websocket.BytesMessage(body: "ab".bytes)
  _ = ws2.close(1000) or stop "close ws"

  assert HttpServer.shutdown(procs, stream_srv, 2.seconds)
  assert HttpServer.shutdown(procs, srv, 2.seconds)
  console.print("http-multicore-ok")
end
"#;

const FAKE_HTTP_TEST_SOURCE: &str = r#"module FakeHttpParity

use HttpServer

fn ignore_res[T, E](r: Result(T, E)) : Unit
  case r
    Ok(_): Unit
    Error(_): Unit
  end
end

test "fake HttpServer covers streaming, SSE, body_reader, and WebSocket under single scheduler and sim"
  http = HttpServer.fake()
  procs = Processes.simulated(7)
  cfg = HttpServer.config("127.0.0.1", 0)
  (port, srv) = HttpServer.start(
    http,
    procs,
    cfg,
    fn(ex)
      case ex.request
        Ok(req):
          if req.path == "/stream"
            case ex.start_stream(200, [("X-Mode", "stream")])
              Ok(w):
                ignore_res(w.write_chunk("aa".bytes))
                ignore_res(w.write_chunk("bb".bytes))
                ignore_res(w.finish)
              Error(_): Unit
            end
          else if req.path == "/sse"
            case ex.start_sse([])
              Ok(sse):
                ignore_res(sse.write_event(Some("1"), Some("e"), "msg"))
                ignore_res(sse.ping)
                sse.close
              Error(_): Unit
            end
          else if req.path == "/ws"
            case ex.upgrade_ws
              Ok(ws):
                case ws.receive(2.seconds)
                  Ok(HttpServer.WsText(t)): ignore_res(ws.send_text("ok:#{t}"))
                  else: Unit
                end
                case ws.receive(2.seconds)
                  Ok(HttpServer.WsBytes(b)): ignore_res(ws.send_bytes(b))
                  else: Unit
                end
                ignore_res(ws.ping("z".bytes))
                ignore_res(ws.close(1000, "done"))
              Error(_): Unit
            end
          else
            ignore_res(HttpServer.respond(ex, HttpServer.text(200, req.body_text or "")))
          end
        Error(_): Unit
      end
    end
  ) or stop "fake start"

  (st1, _, r1) = http.open_fake(port, "POST", "/echo", [], [], "ping".bytes, 2.seconds) or stop "fake echo"
  assert st1 == 200
  b1 = HttpServer.read_all_chunks(r1, 2.seconds) or stop "read echo"
  assert b1.decode_utf8 == Some("ping")

  (st2, _, r2) = http.open_fake(port, "GET", "/stream", [], [], Bytes.empty, 2.seconds) or stop "fake stream"
  assert st2 == 200
  b2 = HttpServer.read_all_chunks(r2, 2.seconds) or stop "read stream"
  assert b2.decode_utf8 == Some("aabb")

  (st3, _, r3) = http.open_fake(port, "GET", "/sse", [], [], Bytes.empty, 2.seconds) or stop "fake sse"
  assert st3 == 200
  b3 = HttpServer.read_all_chunks(r3, 2.seconds) or stop "read sse"
  assert (b3.decode_utf8 or "").contains?("data: msg")

  ws = http.open_fake_ws(port, "GET", "/ws", [], [], Bytes.empty, 2.seconds) or stop "fake ws"
  assert ws.send_text("hello") == Ok(Unit)
  assert ws.receive(2.seconds) == Ok(HttpServer.WsText("ok:hello"))
  assert ws.send_bytes("xy".bytes) == Ok(Unit)
  assert ws.receive(2.seconds) == Ok(HttpServer.WsBytes("xy".bytes))
  assert ws.close(1000, "bye") == Ok(Unit)

  assert HttpServer.shutdown(procs, srv, 2.seconds)
end
"#;

#[test]
fn multicore_process_ops_rich_captures_ask_and_self_swap() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("rich-ops")?;
    let src = dir.join("rich-ops.mo");
    fs::write(&src, RICH_OPS_SOURCE)?;

    for sched in ["1", "2"] {
        let out = Command::new(mo_bin())
            .args(["run", "--schedulers", sched, src.to_str().unwrap_or("")])
            .output()?;
        assert!(
            out.status.success(),
            "rich-ops --schedulers {sched} failed: stdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "rich-ops-ok");
    }
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn multicore_http_server_handles_http_stream_sse_and_ws() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("http-mc")?;
    let src = dir.join("http-multicore.mo");
    fs::write(&src, HTTP_MULTICORE_SOURCE)?;

    for sched in ["1", "2"] {
        let out = Command::new(mo_bin())
            .args(["run", "--schedulers", sched, src.to_str().unwrap_or("")])
            .output()?;
        assert!(
            out.status.success(),
            "http-multicore --schedulers {sched} failed: stdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "http-multicore-ok"
        );
    }

    let fake_src = dir.join("fake-http-parity.mo");
    fs::write(&fake_src, FAKE_HTTP_TEST_SOURCE)?;
    for args in [
        vec!["test", fake_src.to_str().unwrap_or("")],
        vec![
            "test",
            "--sim",
            "--seed",
            "9",
            fake_src.to_str().unwrap_or(""),
        ],
    ] {
        let out = Command::new(mo_bin()).args(&args).output()?;
        assert!(
            out.status.success(),
            "fake-http {args:?} failed: stdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

const UNIFIED_PARITY_SOURCE: &str = r#"module UnifiedParity

use Process
use HttpServer

fn spin_worker(n: Int) : Int
  var acc = 0
  var i = 0
  while i < n
    acc = acc + (i % 7)
    i = i + 1
  end
  acc
end

fn swap_entry(inbox: Mailbox(Int), state: Int) : Unit
  _ = inbox
  _ = state
  Unit
end

test "unused fake ops in test block do not disable multicore run"
  _ = HttpServer.fake()
  procs = Processes.simulated(9)
  assert not procs.code_upgraded?
end

fn main(console: Console, procs: Processes) : Unit
  assert not procs.code_upgraded?

  (pid_closed, box_closed) = Processes.open_mailbox[Int](procs, 4) or stop "open"
  _ = pid_closed
  box_closed.close
  case Process.swap(box_closed, swap_entry, 0)
    Error(Process.NotOwner): Unit
    else: stop "expected NotOwner on closed mailbox swap"
  end

  (reply_pid, reply_box) = Processes.open_mailbox[Int](procs, 8) or stop "reply"
  for _ in 0..4
    r = reply_pid
    w = Process.spawn[Int](
      procs,
      fn(inbox)
        _ = inbox
        v = spin_worker(400)
        case r.send(v)
          Ok(_): Unit
          Error(_): Unit
        end
      end
    ) or stop "spawn"
    _ = w
  end
  var total = 0
  for _ in 0..4
    v = reply_box.receive(5.seconds) or stop "recv"
    total = total + v
  end
  console.print("parity:#{total}")
end
"#;

#[test]
fn multicore_unified_parity_max_work_and_unused_fake_tests() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("unified-parity")?;
    let src = dir.join("unified-parity.mo");
    fs::write(&src, UNIFIED_PARITY_SOURCE)?;

    let test_out = Command::new(mo_bin())
        .args(["test", src.to_str().unwrap_or("")])
        .output()?;
    assert!(
        test_out.status.success(),
        "mo test failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr)
    );

    let mut outputs = Vec::new();
    for sched in ["1", "2"] {
        let plain_out = Command::new(mo_bin())
            .args(["run", "--schedulers", sched, src.to_str().unwrap_or("")])
            .output()?;
        assert!(
            plain_out.status.success(),
            "run --schedulers {sched} failed: stdout={}\nstderr={}",
            String::from_utf8_lossy(&plain_out.stdout),
            String::from_utf8_lossy(&plain_out.stderr)
        );

        let ok_out = Command::new(mo_bin())
            .args([
                "run",
                "--sandbox",
                "--schedulers",
                sched,
                "--max-work",
                "500000",
                src.to_str().unwrap_or(""),
            ])
            .output()?;
        assert!(
            ok_out.status.success(),
            "run --sandbox --schedulers {sched} --max-work 500000 failed: stdout={}\nstderr={}",
            String::from_utf8_lossy(&ok_out.stdout),
            String::from_utf8_lossy(&ok_out.stderr)
        );
        let out_str = String::from_utf8_lossy(&ok_out.stdout).trim().to_string();
        assert_eq!(out_str, String::from_utf8_lossy(&plain_out.stdout).trim());
        outputs.push(out_str);

        let tight_out = Command::new(mo_bin())
            .args([
                "run",
                "--sandbox",
                "--schedulers",
                sched,
                "--max-work",
                "500",
                src.to_str().unwrap_or(""),
            ])
            .output()?;
        assert_eq!(
            tight_out.status.code(),
            Some(70),
            "expected exit 70 on tight --max-work under --schedulers {sched}: stderr={}",
            String::from_utf8_lossy(&tight_out.stderr)
        );
        let stderr = String::from_utf8_lossy(&tight_out.stderr);
        assert!(
            stderr.contains("out of work"),
            "expected out of work defect under --schedulers {sched}: {stderr}"
        );
    }
    assert_eq!(outputs[0], outputs[1]);
    assert!(outputs[0].starts_with("parity:"));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn incoming_monitor_limit_blocks_cross_watcher_flood_on_single_target() -> Result<(), Box<dyn Error>>
{
    let dir = temp_dir("incoming-monitors")?;
    let src = dir.join("incoming-monitors.mo");
    fs::write(
        &src,
        r#"module IncomingMonitors
use Process

fn discard[A, E](r: Result(A, E)) : Unit
  case r
    Ok(_): Unit
    Error(_): Unit
  end
end

fn main(procs: Processes, console: Console) : Unit
  target = Process.spawn[Int](procs, fn(mb)
    discard(mb.receive(5.seconds))
  end) or stop "spawn target"

  (done_pid, done_mb) = Processes.open_mailbox[Int](procs, 16) or stop "done_mb"

  w1 = Process.spawn[Int](procs, fn(mb)
    var i = 0
    while i < 600
      _ = Process.monitor(procs, mb, target) or stop "w1 monitor failed early"
      i = i + 1
    end
    discard(done_pid.send(600))
    discard(mb.receive(5.seconds))
  end) or stop "spawn w1"

  w1_done = done_mb.receive(5.seconds) or stop "wait w1"
  if w1_done != 600
    stop "w1 count mismatch"
  end

  _ = Process.spawn[Int](procs, fn(mb)
    var attached = 0
    var rejected = false
    var i = 0
    while i < 500
      case Process.monitor(procs, mb, target)
        Ok(_): attached = attached + 1
        Error(Process.TooManyMonitors):
          rejected = true
          break
        Error(_): stop "unexpected monitor error"
      end
      i = i + 1
    end
    if rejected
      discard(done_pid.send(attached))
    else
      discard(done_pid.send(-1))
    end
  end) or stop "spawn w2"

  w2_attached = done_mb.receive(5.seconds) or stop "wait w2"
  if w2_attached != 424
    stop "expected 424 monitors before TooManyMonitors, got #{w2_attached}"
  end
  discard(w1.send(0))
  discard(target.send(0))
  console.print("incoming-monitor-cap-ok")
end
"#,
    )?;
    for sched in ["1", "2"] {
        let out = Command::new(mo_bin())
            .args(["run", "--schedulers", sched, src.to_str().unwrap_or("")])
            .output()?;
        assert!(
            out.status.success(),
            "incoming-monitors --schedulers {sched} failed: stdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "incoming-monitor-cap-ok"
        );
    }
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
