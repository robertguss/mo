#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn temp_program(tag: &str, src: &str) -> Result<(PathBuf, PathBuf), Box<dyn Error>> {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mo-proc-test-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let path = dir.join("main.mo");
    fs::write(&path, src)?;
    Ok((dir, path))
}

#[test]
fn fault_isolation_crash_oom_and_infinite_loop_preemption() -> Result<(), Box<dyn Error>> {
    let src = r#"module Main
use Process

enum Msg
  Echo(value: Int, reply: Pid(Int))
end

fn spin() : Unit
  var n = 0
  while true
    n += 1
  end
end

fn main(processes: Processes, console: Console) : Int
  healthy = Process.spawn[Msg](processes, fn(inbox)
    var running = true
    while running
      case inbox.receive(10.seconds)
        Ok(Echo(value: v, reply: r)):
          case r.send(v * 2)
            Ok(_): Unit
            Error(_): Unit
          end
        else:
          running = false
      end
    end
  end) or stop "spawn healthy"

  (_, watch_inbox) = Processes.open_mailbox[Unit](processes, 4) or stop "open watch"

  crasher = Process.spawn[Unit](processes, fn(_in)
    _ = 1 / 0
  end) or stop "spawn crasher"
  m_crash = Process.monitor(processes, watch_inbox, crasher) or stop "mon crash"

  small_opts = Process.SpawnOptions(mailbox_capacity: 4, max_heap_bytes: 262144)
  oomer = processes.spawn[Unit](small_opts, fn(_in)
    _ = Bytes.zeroed(1048576)
  end) or stop "spawn oomer"
  m_oom = Process.monitor(processes, watch_inbox, oomer) or stop "mon oom"

  spinner = Process.spawn[Unit](processes, fn(_in)
    spin()
  end) or stop "spawn spinner"

  reply = Process.ask(processes, healthy, 5.seconds, fn(r) Echo(value: 21, reply: r) end) or stop "ask"
  assert reply == 42

  var saw_crash = false
  var saw_oom = false
  var i = 0
  while i < 2
    case watch_inbox.receive_signal(5.seconds)
      Ok(Process.Down(monitor: m, reason: Process.Stopped(reason: _))):
        if m == m_crash
          saw_crash = true
        end
      Ok(Process.Down(monitor: m, reason: Process.OutOfMemory)):
        if m == m_oom
          saw_oom = true
        end
      else:
        stop "unexpected watch event"
    end
    i += 1
  end
  assert saw_crash and saw_oom

  Process.stop_process(processes, spinner, 0.seconds) or stop "stop spinner"
  Process.stop_process(processes, healthy, 0.seconds) or stop "stop healthy"
  watch_inbox.close
  console.print("isolated")
  0
end
"#;
    let (dir, path) = temp_program("isolation", src)?;
    let started = Instant::now();
    let out = Command::new(mo_bin()).arg("run").arg(&path).output()?;
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"isolated\n");
    assert!(started.elapsed() < Duration::from_secs(5));
    Ok(())
}

#[test]
fn perceus_drop_reclaims_mailboxes_and_wakes_send_wait_with_dead() -> Result<(), Box<dyn Error>> {
    let src = r#"module Main
use Process

fn open_and_drop(processes: Processes) : Unit
  (_, inbox) = Processes.open_mailbox[Int](processes, 1) or stop "open failed"
  _ = inbox
end

fn main(processes: Processes, console: Console) : Int
  var i = 0
  while i < 2500
    open_and_drop(processes)
    i += 1
  end

  (pid_tx, pid_rx) = Processes.open_mailbox[Pid(Int)](processes, 1) or stop "open relay"
  owner = Process.spawn[Unit](processes, fn(owner_inbox)
    (target_pid, target_inbox) = Processes.open_mailbox[Int](processes, 1) or stop "open owned"
    case pid_tx.send(target_pid)
      Ok(_): Unit
      Error(_): Unit
    end
    case owner_inbox.receive(5.seconds)
      Ok(_): stop "owner died"
      else: target_inbox.close
    end
  end) or stop "spawn owner"

  target = pid_rx.receive(5.seconds) or stop "missing target pid"
  assert target.send(1) == Ok(Unit)
  (res_tx, res_rx) = Processes.open_mailbox[Result(Unit, Process.SendError)](processes, 1) or stop "res"
  _ = Process.spawn[Unit](processes, fn(_in)
    outcome = target.send_wait(2, 10.seconds)
    case res_tx.send(outcome)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn waiter"

  case owner.send(Unit)
    Ok(_): Unit
    Error(_): Unit
  end
  assert res_rx.receive(5.seconds) == Ok(Error(Process.Dead))

  big = Bytes.zeroed(4194305)
  (big_pid, big_inbox) = Processes.open_mailbox[Bytes](processes, 1) or stop "open big"
  assert big_pid.send(big) == Error(Process.TooLarge)
  big_inbox.close

  pid_rx.close
  res_rx.close
  console.print("reclaimed")
  0
end
"#;
    let (dir, path) = temp_program("drop-reclaim", src)?;
    let out = Command::new(mo_bin()).arg("run").arg(&path).output()?;
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"reclaimed\n");
    Ok(())
}

#[test]
fn mailbox_and_monitor_ceilings_and_negative_timeout_bug() -> Result<(), Box<dyn Error>> {
    let ceiling_src = r#"module Main
use Process

fn main(processes: Processes) : Int
  idle = Process.spawn[Unit](processes, fn(inbox)
    case inbox.receive(60.seconds)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn idle"
  (_, mon_inbox) = Processes.open_mailbox[Unit](processes, 1) or stop "open mon"
  var i = 0
  while i < 1024
    _ = Process.monitor(processes, mon_inbox, idle) or stop "monitor should succeed"
    i += 1
  end
  assert Process.monitor(processes, mon_inbox, idle) is Error(Process.TooManyMonitors)
  mon_inbox.close
  Process.stop_process(processes, idle, 0.seconds) or stop "stop idle"

  var boxes : List(Mailbox(Int)) = []
  var j = 0
  while j < 2048
    (_, b) = Processes.open_mailbox[Int](processes, 1) or stop "open box"
    boxes = boxes.append(b)
    j += 1
  end
  assert Processes.open_mailbox[Int](processes, 1) is Error(Process.TooManyMailboxes)
  for b in boxes
    b.close
  end
  0
end
"#;
    let (dir, path) = temp_program("ceilings", ceiling_src)?;
    let out = Command::new(mo_bin()).arg("run").arg(&path).output()?;
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let neg_src = r#"module Main
fn main(processes: Processes) : Int
  (_, inbox) = Processes.open_mailbox[Int](processes, 1) or stop "open"
  case inbox.receive(-1.millisecond)
    Ok(_): 0
    Error(_): 1
  end
end
"#;
    let (dir2, path2) = temp_program("neg-timeout", neg_src)?;
    let out2 = Command::new(mo_bin()).arg("run").arg(&path2).output()?;
    let _ = fs::remove_dir_all(&dir2);
    assert_eq!(out2.status.code(), Some(70));
    let stderr = String::from_utf8_lossy(&out2.stderr);
    assert!(
        stderr.contains("negative timeout duration"),
        "stderr: {stderr}"
    );
    Ok(())
}

#[test]
fn direct_style_blocking_tcp_and_sleep_do_not_stall_siblings() -> Result<(), Box<dyn Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let server_stop = Arc::new(AtomicBool::new(false));
    let server_stop_bg = Arc::clone(&server_stop);
    listener.set_nonblocking(true)?;
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !server_stop_bg.load(Ordering::Relaxed) && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    thread::sleep(Duration::from_millis(250));
                    let _ = stream.write_all(b"Z");
                    return;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
            }
        }
    });

    let src = format!(
        r#"module Main
use Process

enum Req
  Fast(reply: Pid(Int))
end

fn main(processes: Processes, clock: Clock, net: Network, console: Console) : Int
  sleeper = Process.spawn[Unit](processes, fn(_in)
    clock.sleep(10.seconds)
  end) or stop "spawn sleeper"

  (tcp_tx, tcp_rx) = Processes.open_mailbox[Int](processes, 1) or stop "open tcp"
  local_net = net.allow_hosts(["127.0.0.1"])
  _ = Process.spawn[Unit](processes, fn(_in)
    conn = local_net.connect("127.0.0.1", {port}, 5.seconds) or stop "connect"
    data = conn.receive(1) or stop "recv"
    case tcp_tx.send(data.size)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn tcp"

  fast_worker = Process.spawn[Req](processes, fn(inbox)
    case inbox.receive(5.seconds)
      Ok(Fast(reply: r)):
        case r.send(77)
          Ok(_): Unit
          Error(_): Unit
        end
      else: Unit
    end
  end) or stop "spawn fast"

  t0 = clock.monotonic
  ans = Process.ask(processes, fast_worker, 5.seconds, fn(r) Fast(reply: r) end) or stop "ask"
  assert ans == 77
  assert clock.monotonic - t0 < 200.milliseconds

  assert tcp_rx.receive(5.seconds) == Ok(1)
  tcp_rx.close
  Process.stop_process(processes, sleeper, 0.seconds) or stop "stop sleeper"
  console.print("concurrent-io-ok")
  0
end
"#
    );

    let (dir, path) = temp_program("direct-io", &src)?;
    let started = Instant::now();
    let out = Command::new(mo_bin()).arg("run").arg(&path).output()?;
    let _ = fs::remove_dir_all(&dir);
    server_stop.store(true, Ordering::Relaxed);
    assert!(server.join().is_ok());
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"concurrent-io-ok\n");
    assert!(started.elapsed() < Duration::from_secs(3));
    Ok(())
}

#[test]
fn all_fake_capabilities_and_actors_share_across_spawned_processes() -> Result<(), Box<dyn Error>> {
    let src = r#"module Main
use Command
use Process

durable actor Counter
  state Int = 0
  calls bump
end

fn bump(state: Int, _now: Time) : (Int, Int)
  next = state + 1
  (next, next)
end

test "all seven fake capabilities and live actor share cleanly across spawned processes"
  processes = Processes.simulated(42)
  files = Files.in_memory({"a.txt": "init"})
  t_start = Time.from_unix_micros(1000000000) or stop "time"
  t_after = Time.from_unix_micros(1005000000) or stop "time2"
  clock = Clock.fixed(t_start)
  net = Network.fake({"example.test:80": {"hi".bytes: "ok".bytes}})
  sqlite = Sqlite.in_memory()
  console = Console.fake()
  cmd = Command.fake(Command.replies([(Command.spec("ping", []), Command.ok_output("pong"))]))
  rng = SecureRandom.seeded(99)
  counter = Actor.start(Counter)

  (done_tx, done_rx) = Processes.open_mailbox[Bool](processes, 2) or stop "open"

  _ = Process.spawn[Unit](processes, fn(_in)
    case files.write_text("b.txt", "from-child")
      Ok(_): Unit
      Error(_): stop "write failed"
    end
    clock.sleep(5.seconds)
    conn = net.connect("example.test", 80, 1.second) or stop "net"
    _ = conn.send("hi".bytes) or stop "send"
    got = conn.receive(2) or stop "recv"
    assert got == "ok".bytes
    db = sqlite.open("shared.db") or stop "db"
    _ = db.run("CREATE TABLE t (x INTEGER)", []) or stop "create"
    _ = db.run("INSERT INTO t VALUES (7)", []) or stop "insert"
    console.print("child-line")
    _ = rng.bytes(8)
    out = cmd.run("ping", [], 1.second) or stop "cmd"
    assert out.stdout == "pong"
    v = counter.bump
    assert v == 1
    case done_tx.send(true)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn worker"

  assert done_rx.receive(10.seconds) == Ok(true)
  done_rx.close

  assert files.read_text("b.txt") == Ok("from-child")
  assert clock.now == t_after
  assert console.printed == ["child-line"]
  assert counter.bump == 2
  db2 = sqlite.open("shared.db") or stop "db2"
  rows = db2.query("SELECT x FROM t", []) or stop "query"
  assert rows.rows.size == 1
end
"#;
    let (dir, path) = temp_program("fake-caps", src)?;
    let out = Command::new(mo_bin()).arg("test").arg(&path).output()?;
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[test]
fn spawn_options_abilities_stop_ownership_demonitor_doc_and_diff() -> Result<(), Box<dyn Error>> {
    let src = r#"module Main
expose run_bounded
use Json
use Process

pub_helper_unused = 0

fn run_bounded(processes: Processes) : Result(Processes, Process.SpawnError)
  processes.max_children(4)
end

fn main(processes: Processes, console: Console) : Int
  opts = Process.default_options()
  encoded_opts = Json.encode(opts)
  assert encoded_opts.contains?("mailbox_capacity")
  assert opts.to_text.contains?("256")
  reason = Process.Stopped(reason: "boom")
  assert Json.encode(reason).contains?("boom")
  assert reason.to_text.contains?("boom")

  assert processes.stop_process(processes.self_id, 0.seconds) == Error(Process.NotOwner)

  sibling = Process.spawn[Unit](processes, fn(inbox)
    case inbox.receive(30.seconds)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn sibling"

  (_, watch_rx) = Processes.open_mailbox[Unit](processes, 4) or stop "open watch"
  mon = Process.monitor(processes, watch_rx, sibling) or stop "monitor sibling"

  sub = processes.max_children(1) or stop "narrow"
  (res_tx, res_rx) = Processes.open_mailbox[Result(Unit, Process.ProcessError)](processes, 2) or stop "open res"
  _ = Process.spawn[Unit](sub, fn(_in)
    sub.demonitor(mon)
    r = sub.stop_process(sibling.id, 0.seconds)
    case res_tx.send(r)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn attacker"

  assert res_rx.receive(5.seconds) == Ok(Error(Process.NotOwner))
  res_rx.close

  assert Process.stop_process(processes, sibling, 0.seconds) == Ok(Unit)
  case watch_rx.receive_signal(5.seconds)
    Ok(Process.Down(monitor: m, reason: Process.Killed)):
      assert m == mon
    else:
      stop "foreign demonitor must not cancel owner's monitor"
  end
  watch_rx.close
  _ = pub_helper_unused
  console.print("abilities-and-ownership-ok")
  0
end
"#;
    let (dir, path) = temp_program("abilities-own", src)?;
    let out = Command::new(mo_bin()).arg("run").arg(&path).output()?;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"abilities-and-ownership-ok\n");

    let symbols = Command::new(mo_bin())
        .args(["check", "--emit=symbols"])
        .arg(&path)
        .output()?;
    assert_eq!(symbols.status.code(), Some(0));
    let sym_text = String::from_utf8_lossy(&symbols.stdout);
    assert!(
        sym_text.contains("\"Processes\""),
        "symbols index must report Processes capability: {sym_text}"
    );

    let next_dir = dir.join("next");
    fs::create_dir_all(&next_dir)?;
    let new_path = next_dir.join("main.mo");
    let widened = src.replace("processes.max_children(4)", "processes.max_children(8)");
    fs::write(&new_path, widened)?;
    let diff = Command::new(mo_bin())
        .args(["diff", "--json"])
        .arg(&path)
        .arg(&new_path)
        .output()?;
    let diff_text = String::from_utf8_lossy(&diff.stdout);
    assert!(
        diff_text.contains("Processes.max_children(4)")
            && diff_text.contains("Processes.max_children(8)"),
        "mo diff must track Processes.max_children narrowing: {diff_text}"
    );

    for query in [
        "Processes.stop_process",
        "Pid.send_wait",
        "Mailbox.receive_signal",
    ] {
        let doc = Command::new(mo_bin()).args(["doc", query]).output()?;
        assert_eq!(
            doc.status.code(),
            Some(0),
            "mo doc {query} failed: {}",
            String::from_utf8_lossy(&doc.stderr)
        );
        let card = String::from_utf8_lossy(&doc.stdout);
        assert!(
            card.contains(query) && card.lines().count() >= 2,
            "unexpected doc card for {query}: {card}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn io_pool_16mib_file_read_and_web_processes_injection() -> Result<(), Box<dyn Error>> {
    let src = r#"module Main
use HttpServer
use Process
use Task
use Web

struct App
  processes: Processes
end

fn pair_handler(processes: Processes) : Map(Text, Int)
  (a, b) = Task.both(processes, fn() 20 end, fn() 22 end)
  {"sum": a + b}
end

fn build_router() : Web.Router(App)
  Web.new[App]().get(
    "/pair",
    fn(app, _wctx) HttpServer.json_status(200, pair_handler(app.processes)) end
  )
end

fn main(processes: Processes, files: Files, console: Console) : Int
  idle = Process.spawn[Unit](processes, fn(inbox)
    case inbox.receive(30.seconds)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn idle"
  data = files.read_bytes("big.bin") or stop "read 16MiB file"
  assert data.size == 16777216
  Process.stop_process(processes, idle, 0.seconds) or stop "stop idle"
  console.print("16mib-ok")
  0
end

test "web route runs simulated Processes via Web.handle"
  router = build_router()
  res = Web.handle(router, App(processes: Processes.simulated(7)), HttpServer.get("/pair"))
  assert res.status == 200
  assert (res.body_text or "").contains?("42")
end
"#;
    let (dir, path) = temp_program("16mib-api", src)?;
    fs::write(dir.join("big.bin"), vec![0xABu8; 16 * 1024 * 1024])?;

    let run_out = Command::new(mo_bin())
        .args(["run", "--root"])
        .arg(&dir)
        .arg(&path)
        .output()?;
    assert_eq!(
        run_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert_eq!(run_out.stdout, b"16mib-ok\n");

    let test_out = Command::new(mo_bin()).arg("test").arg(&path).output()?;
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        test_out.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr)
    );
    Ok(())
}
