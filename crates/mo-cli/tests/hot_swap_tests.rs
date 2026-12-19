#![forbid(unsafe_code)]
#![cfg(unix)]

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use mo_bytecode::{FunctionKind, load};
use mo_host::HostContext;
use mo_vm::{
    ControlledOutcome, DrainOutcome, Engine, Image, Limits, Process, UpgradableMainConfig,
    code_upgrade_channel,
};
use rustix::process::{Pid, Signal, kill_process};

const TIMEOUT: Duration = Duration::from_secs(30);
type TestResult<T> = Result<T, Box<dyn Error>>;
static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> std::io::Result<Self> {
        let seq = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("mo-swap-{tag}-{}-{seq}", std::process::id()));
        if path.exists() {
            let _ = fs::remove_dir_all(&path);
        }
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    #[cfg(target_os = "linux")]
    fn pid(&self) -> Option<u32> {
        self.0.as_ref().map(Child::id)
    }

    fn terminate_and_wait(&mut self) -> TestResult<ExitStatus> {
        let mut child = self.0.take().ok_or("child already waited")?;
        if let Some(pid) = Pid::from_raw(child.id() as i32) {
            let _ = kill_process(pid, Signal::TERM);
        }
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        Ok(child.wait()?)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn compile_wire(dir: &Path, name: &str, src: &str) -> TestResult<(Vec<u8>, u32)> {
    let sub = dir.join(name);
    fs::create_dir_all(&sub)?;
    let src_path = sub.join("main.mo");
    let bc_path = sub.join("main.bc");
    fs::write(&src_path, src)?;
    let out = Command::new(mo_bin())
        .args([
            "emit",
            src_path.to_str().ok_or("bad src path")?,
            "-o",
            bc_path.to_str().ok_or("bad bc path")?,
        ])
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "mo emit failed for {name}: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    let wire = fs::read(&bc_path)?;
    let file = load(&wire).map_err(|e| e.reason)?;
    let mod0 = file.string(file.modules.first().ok_or("no module")?.name);
    let want = format!("{mod0}.main.entry");
    let main_fn = file
        .functions
        .iter()
        .enumerate()
        .find_map(|(i, f)| {
            (f.module == 0 && f.kind == FunctionKind::Function && file.string(f.name) == want)
                .then_some(i as u32)
        })
        .ok_or("missing main entry")?;
    Ok((wire, main_fn))
}

fn wait_for_file(path: &Path, timeout: Duration) -> TestResult<String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path)
            && !text.is_empty()
        {
            return Ok(text);
        }
        thread::sleep(Duration::from_millis(15));
    }
    Err(format!("timed out waiting for {}", path.display()).into())
}

fn wait_for_ready_port(path: &Path, child: &mut ChildGuard) -> TestResult<u16> {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path)
            && let Some(port) = extract_json_u16(&text, "port")
            && port > 0
        {
            return Ok(port);
        }
        if let Some(c) = child.0.as_mut()
            && let Some(status) = c.try_wait()?
        {
            let mut err_buf = String::new();
            if let Some(mut se) = c.stderr.take() {
                let _ = se.read_to_string(&mut err_buf);
            }
            return Err(format!("mo serve exited early with {status}: {err_buf}").into());
        }
        thread::sleep(Duration::from_millis(25));
    }
    Err(format!("timed out waiting for ready file {}", path.display()).into())
}

fn extract_json_u16(text: &str, key: &str) -> Option<u16> {
    let needle = format!("\"{key}\"");
    let pos = text.find(&needle)?;
    let rest = &text[pos + needle.len()..];
    let colon = rest.find(':')?;
    let digits: String = rest[colon + 1..]
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse::<u16>().ok()
}

fn http_get_text(port: u16, path: &str) -> std::io::Result<(u16, String)> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| std::io::Error::other(format!("malformed HTTP response: {text}")))?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| std::io::Error::other(format!("malformed status line: {head}")))?;
    Ok((status, body.to_string()))
}

fn wait_for_http_prefix(port: u16, path: &str, prefix: &str) -> TestResult<String> {
    let deadline = Instant::now() + TIMEOUT;
    let mut last = String::new();
    while Instant::now() < deadline {
        if let Ok((st, body)) = http_get_text(port, path) {
            if st == 200 && body.starts_with(prefix) {
                return Ok(body);
            }
            last = format!("status={st} body={body}");
        }
        thread::sleep(Duration::from_millis(30));
    }
    Err(format!("timed out waiting for prefix {prefix:?} on {path}; last={last}").into())
}

fn run_vm_swap_positive_and_errors(scheduler_workers: usize, engine: Engine) -> TestResult<()> {
    let dir = TempDir::new(&format!("vm-pos-{scheduler_workers}"))?;
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir)?;

    let v1_src = r##"module Main
use Process

enum Msg
  Add(n: Int)
  Done(reply: Pid(Text))
end

fn worker_loop(inbox: Mailbox(Msg), state: (Processes, Int, Text)) : Unit
  (procs, total, id_before) = state
  var cur = total
  var running = true
  while running
    case inbox.receive_signal(5.seconds)
      Ok(Process.Message(Add(n: x))):
        cur = cur + x
      Ok(Process.Message(Done(reply: r))):
        upgraded = Process.code_upgraded?(procs)
        case r.send("v1:#{cur}:#{upgraded}:#{id_before}")
          Ok(_): Unit
          Error(_): Unit
        end
        running = false
      Ok(Process.CodeSwap):
        case Process.swap(inbox, worker_loop, (procs, cur, id_before))
          Ok(_): running = false
          Error(_): running = false
        end
      else:
        running = false
    end
  end
end

fn only_in_v1_loop(_inbox: Mailbox(Int), _state: Int) : Unit
  Unit
end

fn mismatched_loop(_inbox: Mailbox(Int), _state: Int) : Unit
  Unit
end

fn closure_loop(_inbox: Mailbox(Int), _state: fn(Int) : Int) : Unit
  Unit
end

fn swap_err_name(err: Process.SwapError) : Text
  case err
    Process.NotOwner: "NotOwner"
    Process.EntryNotFound: "EntryNotFound"
    Process.SchemaMismatch: "SchemaMismatch"
    Process.UntransferableState: "UntransferableState"
  end
end

fn spawn_error_probes(procs: Processes, reply: Pid(Text)) : Unit
  _ = Process.spawn[Int](procs, fn(inbox)
    inbox.close
    res = Process.swap(inbox, only_in_v1_loop, 0)
    tag = case res
      Ok(_): "unexpected_ok"
      Error(e): swap_err_name(e)
    end
    case reply.send("not_owner=#{tag}")
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn not_owner"

  _ = Process.spawn[Int](procs, fn(inbox)
    res = Process.swap(inbox, closure_loop, fn(x) x + 1 end)
    tag = case res
      Ok(_): "unexpected_ok"
      Error(e): swap_err_name(e)
    end
    case reply.send("untransferable=#{tag}")
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn untransferable"

  _ = Process.spawn[Int](procs, fn(inbox)
    var waiting = true
    while waiting
      case inbox.receive_signal(5.seconds)
        Ok(Process.CodeSwap):
          res = Process.swap(inbox, only_in_v1_loop, 0)
          tag = case res
            Ok(_): "unexpected_ok"
            Error(e): swap_err_name(e)
          end
          case reply.send("entry_missing=#{tag}")
            Ok(_): Unit
            Error(_): Unit
          end
          waiting = false
        else:
          waiting = false
      end
    end
  end) or stop "spawn entry_missing"

  _ = Process.spawn[Int](procs, fn(inbox)
    var waiting = true
    while waiting
      case inbox.receive_signal(5.seconds)
        Ok(Process.CodeSwap):
          res = Process.swap(inbox, mismatched_loop, 42)
          tag = case res
            Ok(_): "unexpected_ok"
            Error(e): swap_err_name(e)
          end
          case reply.send("schema_mismatch=#{tag}")
            Ok(_): Unit
            Error(_): Unit
          end
          waiting = false
        else:
          waiting = false
      end
    end
  end) or stop "spawn schema_mismatch"
  Unit
end

fn main(procs: Processes, files: Files, clock: Clock)
  before_flag = Process.code_upgraded?(procs)
  (probe_pid, probe_inbox) = Processes.open_mailbox[Text](procs, 8) or stop "probe mb"
  spawn_error_probes(procs, probe_pid)

  worker = procs.spawn(
    Process.SpawnOptions(mailbox_capacity: 2, max_heap_bytes: 1073741824),
    fn(inbox)
      clock.sleep(120.milliseconds)
      worker_loop(inbox, (procs, 0, "p?"))
    end
  ) or stop "spawn worker"
  wid = worker.id.to_text

  (sender_done_pid, sender_done_inbox) = Processes.open_mailbox[Unit](procs, 1) or stop "sd mb"
  _ = Process.spawn[Unit](procs, fn(_in)
    case worker.send(Add(n: 1))
      Ok(_): Unit
      Error(_): Unit
    end
    case worker.send(Add(n: 2))
      Ok(_): Unit
      Error(_): Unit
    end
    case worker.send_wait(Add(n: 3), 5.seconds)
      Ok(_): Unit
      Error(_): Unit
    end
    case worker.send_wait(Add(n: 4), 5.seconds)
      Ok(_): Unit
      Error(_): Unit
    end
    case sender_done_pid.send(Unit)
      Ok(_): Unit
      Error(_): Unit
    end
  end) or stop "spawn sender"

  clock.sleep(30.milliseconds)
  case files.write_text("ready.txt", "#{before_flag}:#{wid}")
    Ok(_): Unit
    Error(_): stop "write ready"
  end

  while not Process.code_upgraded?(procs)
    clock.sleep(10.milliseconds)
  end
  after_flag = Process.code_upgraded?(procs)
  _ = sender_done_inbox.receive(5.seconds) or stop "sender wait"
  clock.sleep(30.milliseconds)

  var probes: List(Text) = []
  for _i in 0..4
    case probe_inbox.receive(5.seconds)
      Ok(item): probes = probes.append(item)
      Error(_): probes = probes.append("PROBE_TIMEOUT")
    end
  end
  probes_sorted = probes.sort
  summary = case Process.ask(procs, worker, 5.seconds, fn(r) Done(reply: r) end)
    Ok(s): s
    Error(e): "ASK_ERR:#{e}"
  end
  wid_after = worker.id.to_text
  out = "flags=#{before_flag}->#{after_flag}|wid=#{wid}==#{wid_after}|worker=#{summary}|probes=#{probes_sorted.join(",")}"
  case files.write_text("v1_done.txt", out)
    Ok(_): Unit
    Error(_): stop "write v1_done"
  end
end
"##;

    let v2_src = r##"module Main
use Process

enum Msg
  Add(n: Int)
  Done(reply: Pid(Text))
end

fn worker_loop(inbox: Mailbox(Msg), state: (Processes, Int, Text)) : Unit
  (procs, total, id_before) = state
  var cur = total
  var running = true
  while running
    case inbox.receive_signal(5.seconds)
      Ok(Process.Message(Add(n: x))):
        cur = cur + x * 10
      Ok(Process.Message(Done(reply: r))):
        upgraded = Process.code_upgraded?(procs)
        case r.send("v2:#{cur}:#{upgraded}:#{id_before}")
          Ok(_): Unit
          Error(_): Unit
        end
        running = false
      Ok(Process.CodeSwap): Unit
      else:
        running = false
    end
  end
end

fn mismatched_loop(_inbox: Mailbox(Int), _state: Text) : Unit
  Unit
end

fn closure_loop(_inbox: Mailbox(Int), _state: fn(Int) : Int) : Unit
  Unit
end

fn main(procs: Processes, files: Files, clock: Clock)
  cur_flag = Process.code_upgraded?(procs)
  case files.write_text("v2_started.txt", "v2_flag=#{cur_flag}")
    Ok(_): Unit
    Error(_): stop "write v2"
  end
  clock.sleep(10.seconds)
end
"##;

    let (v1_wire, v1_main) = compile_wire(dir.path(), "v1", v1_src)?;
    let (v2_wire, v2_main) = compile_wire(dir.path(), "v2", v2_src)?;

    let (upgrade_handle, upgrade_rx) = code_upgrade_channel();
    let keep_running = Arc::new(AtomicBool::new(true));
    let keep_for_vm = Arc::clone(&keep_running);
    let work_for_vm = work_dir.clone();

    let vm_thread = thread::spawn(move || -> Result<(), String> {
        let file = load(&v1_wire).map_err(|e| e.reason)?;
        let mut image = Image::init(file, Limits::default()).map_err(|b| b.1.reason)?;
        image
            .set_engine(engine)
            .map_err(|error| error.to_string())?;
        let mut host = HostContext::stdio_with_root(Vec::new(), Vec::new(), Some(&work_for_vm))?;
        let mut keep = move || keep_for_vm.load(Ordering::Acquire);
        let cfg = UpgradableMainConfig {
            image,
            main_fn: v1_main,
            actors_by_name: HashMap::new(),
            external_actors: HashMap::new(),
            limits: Limits::default(),
            scheduler_workers,
            actor_call_timeout: None,
        };
        match Process::run_main_upgradable(cfg, &mut host, upgrade_rx, Some(&mut keep)) {
            ControlledOutcome::Returned(_) | ControlledOutcome::Cancelled => Ok(()),
            ControlledOutcome::Failed(d) | ControlledOutcome::Stopped(d) => Err(d.reason),
        }
    });

    let ready_text = wait_for_file(&work_dir.join("ready.txt"), TIMEOUT)?;
    assert!(
        ready_text.starts_with("false:"),
        "expected false before upgrade, got {ready_text}"
    );

    let gen_id = upgrade_handle
        .activate(v2_wire.clone(), v2_main, HashMap::new(), HashMap::new())
        .map_err(|e| format!("activate failed: {e}"))?;
    assert_eq!(gen_id, 2);

    let v2_text = wait_for_file(&work_dir.join("v2_started.txt"), TIMEOUT)?;
    assert_eq!(v2_text, "v2_flag=false");

    let v1_done = wait_for_file(&work_dir.join("v1_done.txt"), TIMEOUT)?;
    assert!(
        v1_done.contains("flags=false->true"),
        "expected code_upgraded? transition in v1: {v1_done}"
    );
    assert!(
        v1_done.contains("worker=v2:") && v1_done.contains(":false:p?"),
        "expected worker swapped into v2 with code_upgraded?=false: {v1_done}"
    );
    let total_str = v1_done
        .split("worker=v2:")
        .nth(1)
        .and_then(|s| s.split(':').next())
        .ok_or("missing worker total")?;
    let total_val: i64 = total_str.parse()?;
    assert!(
        (10..=100).contains(&total_val),
        "all 4 Add(1,2,3,4) messages must be accounted for across swap/send_wait (got {total_val}): {v1_done}"
    );
    assert!(
        v1_done.contains("entry_missing=EntryNotFound"),
        "missing EntryNotFound: {v1_done}"
    );
    assert!(
        v1_done.contains("not_owner=NotOwner"),
        "missing NotOwner: {v1_done}"
    );
    assert!(
        v1_done.contains("schema_mismatch=SchemaMismatch"),
        "missing SchemaMismatch: {v1_done}"
    );
    assert!(
        v1_done.contains("untransferable=UntransferableState"),
        "missing UntransferableState: {v1_done}"
    );

    let drain_res = upgrade_handle.drain_old(3000, false);
    assert_eq!(
        drain_res,
        Ok(DrainOutcome::Drained),
        "old generation must reclaim automatically once all old procs swap/exit"
    );

    let gen3_id = upgrade_handle
        .activate(v2_wire, v2_main, HashMap::new(), HashMap::new())
        .map_err(|e| format!("back-to-back activate failed: {e}"))?;
    assert_eq!(gen3_id, 3);
    let drain_gen2 = upgrade_handle.drain_old(3000, true);
    assert!(
        matches!(
            drain_gen2,
            Ok(DrainOutcome::Drained | DrainOutcome::Purged { .. })
        ),
        "expected gen 2 drain or purge, got {drain_gen2:?}"
    );

    keep_running.store(false, Ordering::Release);
    vm_thread.join().map_err(|_| "vm thread panicked")??;
    Ok(())
}

fn run_vm_force_purge(scheduler_workers: usize, engine: Engine) -> TestResult<()> {
    let dir = TempDir::new(&format!("vm-purge-{scheduler_workers}"))?;
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir)?;

    let v1_src = r##"module Main
use Process

fn watcher_loop(inbox: Mailbox(Unit), state: (Files, Text)) : Unit
  (files, target_id) = state
  var running = true
  while running
    case inbox.receive_signal(5.seconds)
      Ok(Process.CodeSwap):
        case Process.swap(inbox, watcher_loop, (files, target_id))
          Ok(_): running = false
          Error(_): running = false
        end
      Ok(Process.Down(monitor: _, reason: Process.CodePurged)):
        case files.write_text("purged.txt", "v1:#{target_id}")
          Ok(_): Unit
          Error(_): Unit
        end
        running = false
      else:
        running = false
    end
  end
end

fn main(procs: Processes, files: Files, clock: Clock)
  stubborn = Process.spawn[Unit](procs, fn(inbox)
    var alive = true
    while alive
      case inbox.receive_signal(1.second)
        Ok(Process.CodeSwap): Unit
        Error(Process.TimedOut): Unit
        else: alive = false
      end
    end
  end) or stop "spawn stubborn"
  sid = stubborn.id.to_text

  _ = procs.spawn[Unit](
    Process.SpawnOptions(mailbox_capacity: 64, max_heap_bytes: 1073741824),
    fn(inbox)
      _ = procs.monitor(inbox, stubborn.id) or stop "monitor"
      watcher_loop(inbox, (files, sid))
    end
  ) or stop "spawn watcher"

  clock.sleep(30.milliseconds)
  case files.write_text("ready.txt", sid)
    Ok(_): Unit
    Error(_): stop "write ready"
  end
  while not Process.code_upgraded?(procs)
    clock.sleep(10.milliseconds)
  end
end
"##;

    let v2_src = r##"module Main
use Process

fn watcher_loop(inbox: Mailbox(Unit), state: (Files, Text)) : Unit
  (files, target_id) = state
  var running = true
  while running
    case inbox.receive_signal(5.seconds)
      Ok(Process.Down(monitor: _, reason: Process.CodePurged)):
        case files.write_text("purged.txt", "v2:#{target_id}")
          Ok(_): Unit
          Error(_): Unit
        end
        running = false
      Ok(Process.CodeSwap): Unit
      else:
        running = false
    end
  end
end

fn main(_procs: Processes, files: Files, clock: Clock)
  case files.write_text("v2_up.txt", "up")
    Ok(_): Unit
    Error(_): stop "write v2_up"
  end
  clock.sleep(10.seconds)
end
"##;

    let (v1_wire, v1_main) = compile_wire(dir.path(), "v1", v1_src)?;
    let (v2_wire, v2_main) = compile_wire(dir.path(), "v2", v2_src)?;

    let (upgrade_handle, upgrade_rx) = code_upgrade_channel();
    let keep_running = Arc::new(AtomicBool::new(true));
    let keep_for_vm = Arc::clone(&keep_running);
    let work_for_vm = work_dir.clone();

    let vm_thread = thread::spawn(move || -> Result<(), String> {
        let file = load(&v1_wire).map_err(|e| e.reason)?;
        let mut image = Image::init(file, Limits::default()).map_err(|b| b.1.reason)?;
        image
            .set_engine(engine)
            .map_err(|error| error.to_string())?;
        let mut host = HostContext::stdio_with_root(Vec::new(), Vec::new(), Some(&work_for_vm))?;
        let mut keep = move || keep_for_vm.load(Ordering::Acquire);
        let cfg = UpgradableMainConfig {
            image,
            main_fn: v1_main,
            actors_by_name: HashMap::new(),
            external_actors: HashMap::new(),
            limits: Limits::default(),
            scheduler_workers,
            actor_call_timeout: None,
        };
        match Process::run_main_upgradable(cfg, &mut host, upgrade_rx, Some(&mut keep)) {
            ControlledOutcome::Returned(_) | ControlledOutcome::Cancelled => Ok(()),
            ControlledOutcome::Failed(d) | ControlledOutcome::Stopped(d) => Err(d.reason),
        }
    });

    let stubborn_id = wait_for_file(&work_dir.join("ready.txt"), TIMEOUT)?;
    let stubborn_short = format!(
        "p{}",
        stubborn_id
            .chars()
            .filter(char::is_ascii_digit)
            .collect::<String>()
    );
    upgrade_handle
        .activate(v2_wire, v2_main, HashMap::new(), HashMap::new())
        .map_err(|e| format!("activate failed: {e}"))?;
    let _ = wait_for_file(&work_dir.join("v2_up.txt"), TIMEOUT)?;
    thread::sleep(Duration::from_millis(80));

    let busy = upgrade_handle.drain_old(150, false);
    match busy {
        Err(msg) => assert!(
            msg.contains(&stubborn_short),
            "drain refusal must list stubborn pid {stubborn_short}, got: {msg}"
        ),
        Ok(other) => return Err(format!("expected drain refusal, got {other:?}").into()),
    }

    let purged = upgrade_handle.drain_old(2000, true);
    assert_eq!(
        purged,
        Ok(DrainOutcome::Purged { count: 1 }),
        "force_purge must purge the 1 stubborn old process"
    );

    let purged_obs = wait_for_file(&work_dir.join("purged.txt"), TIMEOUT)?;
    assert_eq!(
        purged_obs,
        format!("v2:{stubborn_id}"),
        "swapped v2 watcher must observe Down(CodePurged) for stubborn process"
    );

    keep_running.store(false, Ordering::Release);
    vm_thread.join().map_err(|_| "vm thread panicked")??;
    Ok(())
}

#[test]
fn process_swap_single_and_multicore_paths_errors_and_force_purge() -> TestResult<()> {
    for workers in [1usize, 4usize] {
        run_vm_swap_positive_and_errors(workers, Engine::Vm)?;
        run_vm_force_purge(workers, Engine::Vm)?;
    }
    Ok(())
}

#[test]
fn jit_process_swap_and_force_purge_on_single_and_multiple_workers() -> TestResult<()> {
    if !Engine::Jit.is_available() {
        return Ok(());
    }
    for workers in [1, 4] {
        run_vm_swap_positive_and_errors(workers, Engine::Jit)?;
        run_vm_force_purge(workers, Engine::Jit)?;
    }
    Ok(())
}

#[test]
fn vopr_1000_seeds_code_swap_pubsub_determinism_and_minimal_shrink() -> TestResult<()> {
    let dir = TempDir::new("vopr-swap")?;
    let ok_dir = dir.path().join("ok");
    let buggy_dir = dir.path().join("buggy");
    fs::create_dir_all(&ok_dir)?;
    fs::create_dir_all(&buggy_dir)?;
    let ok_path = ok_dir.join("main.mo");
    let ok_src = r##"module Main
use Process
use PubSub

enum CounterCmd
  Inc(n: Int)
  Read(reply: Pid(Int))
  Stop(reply: Pid(Unit))
end

fn counter_loop(inbox: Mailbox(CounterCmd), total: Int) : Unit
  var cur = total
  var running = true
  while running
    case inbox.receive_signal(5.seconds)
      Ok(Process.Message(Inc(n: x))):
        cur = cur + x
      Ok(Process.Message(Read(reply: r))):
        case r.send(cur)
          Ok(_): Unit
          Error(_): Unit
        end
      Ok(Process.Message(Stop(reply: r))):
        case r.send(Unit)
          Ok(_): Unit
          Error(_): Unit
        end
        running = false
      Ok(Process.CodeSwap):
        case Process.swap(inbox, counter_loop, cur)
          Ok(_): running = false
          Error(_): running = false
        end
      else:
        running = false
    end
  end
end

test "pubsub and stateful counter survive code swaps with zero lost messages"
  procs = Processes.simulated(1)
  pubsub = PubSub.start[Int](procs) or stop "pubsub"
  ps_id_before = pubsub.id
  (sub_pid, sub_inbox) = procs.open_mailbox(16) or stop "sub"
  assert PubSub.subscribe(procs, pubsub, "events", sub_pid) == Ok(Unit)

  counter = Process.spawn[CounterCmd](procs, fn(inbox)
    counter_loop(inbox, 0)
  end) or stop "counter"
  ctr_id_before = counter.id

  for i in 1..6
    case PubSub.publish(pubsub, "events", i)
      Ok(_): Unit
      Error(_): stop "publish"
    end
    case counter.send(Inc(n: i))
      Ok(_): Unit
      Error(_): stop "send inc"
    end
  end

  var pub_sum = 0
  for _i in 1..6
    v = sub_inbox.receive(5.seconds) or stop "missing pubsub message"
    pub_sum = pub_sum + v
  end
  assert pub_sum == 15

  ctr_sum = Process.ask(procs, counter, 5.seconds, fn(r) Read(reply: r) end) or stop "read"
  assert ctr_sum == 15
  assert pubsub.id == ps_id_before
  assert counter.id == ctr_id_before

  assert Process.ask(procs, counter, 5.seconds, fn(r) Stop(reply: r) end) == Ok(Unit)
  assert PubSub.shutdown(procs, pubsub)
end
"##;
    fs::write(&ok_path, ok_src)?;

    let runs_1000 = Command::new(mo_bin())
        .args([
            "test",
            "--sim",
            "--sim-code-swaps",
            "--sim-runs",
            "1000",
            "--seed",
            "1",
        ])
        .arg(&ok_path)
        .output()?;
    assert!(
        runs_1000.status.success(),
        "1000-seed VOPR code swap suite failed: stdout={} stderr={}",
        String::from_utf8_lossy(&runs_1000.stdout),
        String::from_utf8_lossy(&runs_1000.stderr)
    );

    let det1 = Command::new(mo_bin())
        .args(["test", "--sim", "--sim-code-swaps", "--seed", "42"])
        .arg(&ok_path)
        .output()?;
    let det2 = Command::new(mo_bin())
        .args(["test", "--sim", "--sim-code-swaps", "--seed", "42"])
        .arg(&ok_path)
        .output()?;
    assert!(det1.status.success() && det2.status.success());
    assert_eq!(
        det1.stdout, det2.stdout,
        "VOPR replay must be byte-identical for fixed seed"
    );

    let buggy_path = buggy_dir.join("main.mo");
    let buggy_src = r##"module Main
use Process

enum Cmd
  Inc(n: Int)
  Read(reply: Pid(Int))
end

fn buggy_loop(inbox: Mailbox(Cmd), total: Int) : Unit
  var cur = total
  var running = true
  while running
    case inbox.receive_signal(5.seconds)
      Ok(Process.Message(Inc(n: x))):
        cur = cur + x
      Ok(Process.Message(Read(reply: r))):
        case r.send(cur)
          Ok(_): Unit
          Error(_): Unit
        end
        running = false
      Ok(Process.CodeSwap):
        case Process.swap(inbox, buggy_loop, 0)
          Ok(_): running = false
          Error(_): running = false
        end
      else:
        running = false
    end
  end
end

test "planted swap state loss is caught and shrunk"
  procs = Processes.simulated(1)
  w = Process.spawn[Cmd](procs, fn(inbox)
    buggy_loop(inbox, 0)
  end) or stop "spawn"
  for i in 1..6
    case w.send(Inc(n: i))
      Ok(_): Unit
      Error(_): stop "send"
    end
  end
  got = Process.ask(procs, w, 5.seconds, fn(r) Read(reply: r) end) or stop "read"
  assert got == 15
end
"##;
    fs::write(&buggy_path, buggy_src)?;

    let fail_out = Command::new(mo_bin())
        .args([
            "test",
            "--sim",
            "--sim-code-swaps",
            "--seed",
            "1",
            "--sim-runs",
            "32",
        ])
        .arg(&buggy_path)
        .output()?;
    assert!(
        !fail_out.status.success(),
        "VOPR must catch planted CodeSwap state-drop bug"
    );
    let stdout = String::from_utf8(fail_out.stdout)?;
    assert!(
        stdout.contains("minimal faults ("),
        "expected shrunk fault report: {stdout}"
    );
    assert!(
        stdout.contains("code_swap("),
        "expected shrunk code_swap fault: {stdout}"
    );
    assert!(
        stdout.contains("reproduce: mo test --sim --seed ") && stdout.contains("--sim-code-swaps"),
        "expected --sim-code-swaps reproduce command: {stdout}"
    );
    let seed = stdout
        .split("sim seed ")
        .nth(1)
        .map(|s| {
            s.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|d| d.parse::<u64>().ok())
        .ok_or("missing sim seed in shrunk output")?;

    let repro = Command::new(mo_bin())
        .args([
            "test",
            "--sim",
            "--sim-code-swaps",
            "--seed",
            &seed.to_string(),
        ])
        .arg(&buggy_path)
        .output()?;
    assert!(!repro.status.success());
    let repro_out = String::from_utf8(repro.stdout)?;
    assert!(
        repro_out.contains("code_swap("),
        "reproduced seed must trigger code_swap failure: {repro_out}"
    );
    Ok(())
}

fn live_soak_program(version: &str) -> String {
    format!(
        r##"module Main
use HttpServer
use PubSub
use Web
use Process

struct LedgerState
  hits: Int
  relay_started: Bool
  pubsub_pid: Text
  pub_sent: Int
  pub_recv: Int
  versions: List(Text)
end

durable actor Ledger
  state LedgerState = LedgerState(
    hits: 0,
    relay_started: false,
    pubsub_pid: "",
    pub_sent: 0,
    pub_recv: 0,
    versions: []
  )
  calls hit, relay_ready, mark_relay, record_tick, stats
end

fn hit(s: LedgerState, _t: Time) : (LedgerState, Int)
  var next = s
  next.hits = s.hits + 1
  (next, next.hits)
end

fn relay_ready(s: LedgerState, _t: Time) : Bool
  s.relay_started
end

fn mark_relay(s: LedgerState, _t: Time, pid: Text) : (LedgerState, Unit)
  var next = s
  next.relay_started = true
  next.pubsub_pid = pid
  (next, Unit)
end

fn record_tick(s: LedgerState, _t: Time, ver: Text, pid: Text, ok: Bool) : (LedgerState, Unit)
  var next = s
  next.pub_sent = s.pub_sent + 1
  if ok
    next.pub_recv = s.pub_recv + 1
  end
  if next.pubsub_pid != pid
    next.pubsub_pid = "MISMATCH:#{{next.pubsub_pid}}!=#{{pid}}"
  end
  if not next.versions.contains?(ver)
    next.versions = next.versions.append(ver)
  end
  (next, Unit)
end

fn stats(s: LedgerState, _t: Time) : Text
  "#{{s.hits}}|#{{s.pubsub_pid}}|#{{s.pub_sent}}|#{{s.pub_recv}}|#{{s.versions.join(",")}}"
end

struct Ctx
  ledger: Ledger
  clock: Clock
end

fn relay_loop(inbox: Mailbox(Unit), state: (Processes, Pid(PubSub.PubSubCmd(Int)), Ledger, Int)) : Unit
  (procs, ps, ledger, seq_init) = state
  var seq = seq_init
  var running = true
  while running
    case inbox.receive_signal(30.milliseconds)
      Ok(Process.CodeSwap):
        case Process.swap(inbox, relay_loop, (procs, ps, ledger, seq))
          Ok(_): running = false
          Error(_): running = false
        end
      Error(Process.TimedOut):
        case procs.open_mailbox[Int](4)
          Error(_): running = false
          Ok((sub_pid, sub_inbox)):
            case PubSub.subscribe(procs, ps, "tick-#{{seq}}", sub_pid)
              Ok(_): Unit
              Error(_): Unit
            end
            case PubSub.publish(ps, "tick-#{{seq}}", seq)
              Ok(_): Unit
              Error(_): Unit
            end
            got = case sub_inbox.receive(2.seconds)
              Ok(v): v == seq
              Error(_): false
            end
            case PubSub.unsubscribe(ps, "tick-#{{seq}}", sub_pid)
              Ok(_): Unit
              Error(_): Unit
            end
            sub_inbox.close
            ledger.record_tick("{version}", ps.id.to_text, got)
            seq = seq + 1
        end
      else:
        running = false
    end
  end
end

fn main(http: HttpServer, procs: Processes, env: Env, clock: Clock, ledger: Ledger)
  port = case env.get("MO_PORT")
    Some(s): s.to_int or 0
    None: 0
  end
  ready = ledger.relay_ready
  if not ready
    ps = PubSub.start[Int](procs) or stop "pubsub"
    ledger.mark_relay(ps.id.to_text)
    _ = procs.spawn[Unit](
      Process.SpawnOptions(mailbox_capacity: 64, max_heap_bytes: 1073741824),
      fn(ctrl_inbox)
        relay_loop(ctrl_inbox, (procs, ps, ledger, 1))
      end
    ) or stop "spawn relay"
  end
  listener = HttpServer.listen(http, HttpServer.config("127.0.0.1", port)) or stop "listen"
  router = Web.new[Ctx]().get("/ver", fn(c, _w)
    n = c.ledger.hit
    HttpServer.text(200, "{version}:#{{n}}")
  end).get("/slow", fn(c, _w)
    c.clock.sleep(150.milliseconds)
    HttpServer.text(200, "slow-{version}")
  end).get("/stats", fn(c, _w)
    HttpServer.text(200, c.ledger.stats)
  end)
  case Web.serve(router, Ctx(ledger: ledger, clock: clock), listener, procs)
    Ok(_): Unit
    Error(_): Unit
  end
end
"##
    )
}

fn run_live_three_push_soak(schedulers: Option<usize>, engine: Engine) -> TestResult<()> {
    let tag = match schedulers {
        Some(n) => format!("soak-s{n}"),
        None => "soak-default".to_string(),
    };
    let dir = TempDir::new(&tag)?;
    let v1_dir = dir.path().join("v1");
    let v2_dir = dir.path().join("v2");
    let v3_dir = dir.path().join("v3");
    let data_dir = dir.path().join("data");
    fs::create_dir_all(&v1_dir)?;
    fs::create_dir_all(&v2_dir)?;
    fs::create_dir_all(&v3_dir)?;
    fs::create_dir_all(&data_dir)?;

    fs::write(v1_dir.join("main.mo"), live_soak_program("v1"))?;
    fs::write(v2_dir.join("main.mo"), live_soak_program("v2"))?;
    fs::write(v3_dir.join("main.mo"), live_soak_program("v3"))?;

    let admin_socket = dir.path().join("admin.sock");
    let ready_file = dir.path().join("ready.json");

    let mut cmd = Command::new(mo_bin());
    cmd.args([
        "serve",
        v1_dir.join("main.mo").to_str().ok_or("v1 path")?,
        "--data",
        data_dir.to_str().ok_or("data path")?,
        "--port",
        "0",
        "--bind",
        "127.0.0.1",
        "--admin-socket",
        admin_socket.to_str().ok_or("sock path")?,
        "--ready-file",
        ready_file.to_str().ok_or("ready path")?,
        "--unconfined",
    ]);
    if let Some(n) = schedulers {
        cmd.args(["--schedulers", &n.to_string()]);
    }
    cmd.args(["--engine", &engine.to_string()]);
    let mut serve = ChildGuard::new(cmd.stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?);

    let port = wait_for_ready_port(&ready_file, &mut serve)?;
    let _ = wait_for_http_prefix(port, "/ver", "v1:")?;

    let stop_load = Arc::new(AtomicBool::new(false));
    let ok_reqs = Arc::new(AtomicUsize::new(0));
    let err_reqs = Arc::new(AtomicUsize::new(0));
    let mut load_threads = Vec::new();
    for _ in 0..3 {
        let stop = Arc::clone(&stop_load);
        let ok = Arc::clone(&ok_reqs);
        let err = Arc::clone(&err_reqs);
        load_threads.push(thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match http_get_text(port, "/ver") {
                    Ok((200, body))
                        if body.starts_with("v1:")
                            || body.starts_with("v2:")
                            || body.starts_with("v3:") =>
                    {
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {
                        err.fetch_add(1, Ordering::Relaxed);
                    }
                }
                thread::sleep(Duration::from_millis(8));
            }
        }));
    }

    let slow_handle = thread::spawn(move || http_get_text(port, "/slow"));
    thread::sleep(Duration::from_millis(25));

    let push2 = Command::new(mo_bin())
        .args([
            "push",
            v2_dir.join("main.mo").to_str().ok_or("v2 path")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock path")?,
        ])
        .output()?;
    assert!(
        push2.status.success(),
        "push v2 failed: stdout={} stderr={}",
        String::from_utf8_lossy(&push2.stdout),
        String::from_utf8_lossy(&push2.stderr)
    );
    let _ = wait_for_http_prefix(port, "/ver", "v2:")?;
    let (slow_st, slow_body) = slow_handle.join().map_err(|_| "slow thread panicked")??;
    assert_eq!(slow_st, 200);
    assert!(
        slow_body == "slow-v1" || slow_body == "slow-v2",
        "unexpected slow response: {slow_body}"
    );
    thread::sleep(Duration::from_millis(120));

    let push3 = Command::new(mo_bin())
        .args([
            "push",
            v3_dir.join("main.mo").to_str().ok_or("v3 path")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock path")?,
        ])
        .output()?;
    assert!(
        push3.status.success(),
        "push v3 failed: stdout={} stderr={}",
        String::from_utf8_lossy(&push3.stdout),
        String::from_utf8_lossy(&push3.stderr)
    );
    let _ = wait_for_http_prefix(port, "/ver", "v3:")?;
    thread::sleep(Duration::from_millis(120));

    stop_load.store(true, Ordering::Release);
    for t in load_threads {
        let _ = t.join();
    }

    assert_eq!(
        err_reqs.load(Ordering::Relaxed),
        0,
        "zero dropped or failed HTTP requests required across v1->v2->v3"
    );
    assert!(
        ok_reqs.load(Ordering::Relaxed) >= 20,
        "expected continuous HTTP traffic during upgrades"
    );

    let (st, stats_body) = http_get_text(port, "/stats")?;
    assert_eq!(st, 200);
    let parts: Vec<&str> = stats_body.split('|').collect();
    assert_eq!(parts.len(), 5, "unexpected stats format: {stats_body}");
    let pubsub_pid = parts[1];
    let pub_sent: u64 = parts[2].parse()?;
    let pub_recv: u64 = parts[3].parse()?;
    let versions = parts[4];
    assert!(
        pubsub_pid.starts_with("ProcessId(") && !pubsub_pid.contains("MISMATCH"),
        "PubSub ProcessId must stay unchanged across v1->v2->v3: {stats_body}"
    );
    assert!(
        pub_sent >= 3 && pub_sent == pub_recv,
        "zero lost PubSub messages required across v1->v2->v3: {stats_body}"
    );
    assert!(
        versions.contains("v1") && versions.contains("v2") && versions.contains("v3"),
        "relay process must have swapped through v1, v2, and v3: {stats_body}"
    );

    let exit = serve.terminate_and_wait()?;
    assert!(exit.success(), "mo serve should exit 0 on SIGTERM");
    Ok(())
}

#[test]
fn live_mo_serve_three_sequential_pushes_zero_drop_http_and_pubsub() -> TestResult<()> {
    run_live_three_push_soak(None, Engine::Vm)?;
    run_live_three_push_soak(Some(1), Engine::Vm)?;
    Ok(())
}

#[test]
fn live_mo_serve_jit_survives_three_generations_with_http_and_pubsub() -> TestResult<()> {
    if Engine::Jit.is_available() {
        run_live_three_push_soak(Some(4), Engine::Jit)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn read_vm_rss_kib(pid: u32) -> Option<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

fn hot_rss_program(generation: usize) -> String {
    format!(
        r##"module Main
use HttpServer
use Web

struct CounterState
  hits: Int
end

durable actor Counter
  state CounterState = CounterState(hits: 0)
  calls bump
end

fn bump(s: CounterState, _t: Time) : (CounterState, Int)
  var acc = 0
  for i in 0..200
    acc += i
  end
  next = CounterState(hits: s.hits + 1)
  (next, next.hits + acc - 19900)
end

struct Ctx
  counter: Counter
end

fn main(env: Env, http: HttpServer, procs: Processes, counter: Counter)
  port = case env.get("PORT")
    Some(text): text.to_int or 0
    None: 0
  end
  listener = HttpServer.listen(http, HttpServer.config("127.0.0.1", port)) or stop "listen"
  router = Web.new[Ctx]().get("/hot", fn(c, _w)
    var sum = 0
    for i in 0..200
      sum += i
    end
    n = c.counter.bump
    HttpServer.text(200, "v{generation}:#{{n}}:#{{sum}}")
  end)
  case Web.serve(router, Ctx(counter: counter), listener, procs)
    Ok(_): Unit
    Error(_): Unit
  end
end
"##
    )
}

#[test]
fn live_mo_serve_jit_ten_pushes_keep_rss_bounded() -> TestResult<()> {
    if !Engine::Jit.is_available() {
        return Ok(());
    }
    let dir = TempDir::new("jit-rss-10push")?;
    let data_dir = dir.path().join("data");
    fs::create_dir_all(&data_dir)?;
    let src_path = dir.path().join("main.mo");
    fs::write(&src_path, hot_rss_program(0))?;

    let admin_socket = dir.path().join("admin.sock");
    let ready_file = dir.path().join("ready.json");
    let mut cmd = Command::new(mo_bin());
    cmd.args([
        "serve",
        src_path.to_str().ok_or("src path")?,
        "--data",
        data_dir.to_str().ok_or("data path")?,
        "--port",
        "0",
        "--bind",
        "127.0.0.1",
        "--admin-socket",
        admin_socket.to_str().ok_or("sock path")?,
        "--ready-file",
        ready_file.to_str().ok_or("ready path")?,
        "--schedulers",
        "2",
        "--engine",
        "jit",
        "--unconfined",
    ]);
    let mut serve = ChildGuard::new(cmd.stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?);
    let port = wait_for_ready_port(&ready_file, &mut serve)?;
    let _ = wait_for_http_prefix(port, "/hot", "v0:")?;

    #[cfg(target_os = "linux")]
    let mut baseline_rss_kib: Option<u64> = None;

    for generation in 1..=10 {
        let gen_dir = dir.path().join(format!("v{generation}"));
        fs::create_dir_all(&gen_dir)?;
        let gen_src = gen_dir.join("main.mo");
        fs::write(&gen_src, hot_rss_program(generation))?;
        let push = Command::new(mo_bin())
            .args([
                "push",
                gen_src.to_str().ok_or("gen src")?,
                "--admin-socket",
                admin_socket.to_str().ok_or("sock path")?,
            ])
            .output()?;
        assert!(
            push.status.success(),
            "push v{generation} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&push.stdout),
            String::from_utf8_lossy(&push.stderr)
        );
        let body = wait_for_http_prefix(port, "/hot", &format!("v{generation}:"))?;
        assert!(body.ends_with(":19900"), "unexpected hot body: {body}");
        for _ in 0..3 {
            let rep = wait_for_http_prefix(port, "/hot", &format!("v{generation}:"))?;
            assert!(rep.ends_with(":19900"), "{rep}");
        }
        #[cfg(target_os = "linux")]
        if generation == 2
            && let Some(pid) = serve.pid()
        {
            baseline_rss_kib = read_vm_rss_kib(pid);
        }
    }

    #[cfg(target_os = "linux")]
    if let (Some(base_kib), Some(pid)) = (baseline_rss_kib, serve.pid())
        && let Some(final_kib) = read_vm_rss_kib(pid)
    {
        assert!(
            final_kib <= base_kib + 32_768,
            "JIT RSS grew excessively across 10 mo push swaps: baseline={base_kib} KiB, final={final_kib} KiB"
        );
    }

    let exit = serve.terminate_and_wait()?;
    assert!(exit.success(), "mo serve should exit 0 on SIGTERM");
    Ok(())
}

fn force_purge_program(version: &str, spawn_stubborn: bool) -> String {
    let start_workers = if spawn_stubborn {
        r#"  started = audit.is_started
  if not started
    stubborn = Process.spawn[Unit](procs, fn(inbox)
      var alive = true
      while alive
        case inbox.receive_signal(1.second)
          Ok(Process.CodeSwap): Unit
          Error(Process.TimedOut): Unit
          else: alive = false
        end
      end
    end) or stop "spawn stubborn"
    sid = stubborn.id.to_text
    audit.mark_started(sid)
    _ = procs.spawn[Unit](
      Process.SpawnOptions(mailbox_capacity: 64, max_heap_bytes: 1073741824),
      fn(inbox)
        _ = procs.monitor(inbox, stubborn.id) or stop "monitor"
        watcher_loop(inbox, (audit, sid))
      end
    ) or stop "spawn watcher"
  end"#
    } else {
        ""
    };
    format!(
        r##"module Main
use HttpServer
use Web
use Process

struct AuditState
  started: Bool
  stubborn_pid: Text
  purged: List(Text)
end

durable actor Audit
  state AuditState = AuditState(started: false, stubborn_pid: "", purged: [])
  calls is_started, mark_started, record_purge, report
end

fn is_started(s: AuditState, _t: Time) : Bool
  s.started
end

fn mark_started(s: AuditState, _t: Time, pid: Text) : (AuditState, Unit)
  var next = s
  next.started = true
  next.stubborn_pid = pid
  (next, Unit)
end

fn record_purge(s: AuditState, _t: Time, pid: Text) : (AuditState, Unit)
  var next = s
  next.purged = s.purged.append(pid)
  (next, Unit)
end

fn report(s: AuditState, _t: Time) : Text
  "#{{s.stubborn_pid}}|#{{s.purged.join(",")}}"
end

fn watcher_loop(inbox: Mailbox(Unit), state: (Audit, Text)) : Unit
  (audit, sid) = state
  var running = true
  while running
    case inbox.receive_signal(5.seconds)
      Ok(Process.CodeSwap):
        case Process.swap(inbox, watcher_loop, (audit, sid))
          Ok(_): running = false
          Error(_): running = false
        end
      Ok(Process.Down(monitor: _, reason: Process.CodePurged)):
        audit.record_purge(sid)
        running = false
      Error(Process.TimedOut): Unit
      else:
        running = false
    end
  end
end

struct Ctx
  audit: Audit
end

fn main(http: HttpServer, procs: Processes, env: Env, audit: Audit)
  port = case env.get("MO_PORT")
    Some(s): s.to_int or 0
    None: 0
  end
{start_workers}
  listener = HttpServer.listen(http, HttpServer.config("127.0.0.1", port)) or stop "listen"
  router = Web.new[Ctx]().get("/ver", fn(_c, _w)
    HttpServer.text(200, "{version}")
  end).get("/audit", fn(c, _w)
    HttpServer.text(200, c.audit.report)
  end)
  case Web.serve(router, Ctx(audit: audit), listener, procs)
    Ok(_): Unit
    Error(_): Unit
  end
end
"##
    )
}

#[test]
fn live_mo_serve_overlapping_push_refusal_and_force_purge() -> TestResult<()> {
    let dir = TempDir::new("live-purge")?;
    let v1_dir = dir.path().join("v1");
    let v2_dir = dir.path().join("v2");
    let v3_dir = dir.path().join("v3");
    let data_dir = dir.path().join("data");
    fs::create_dir_all(&v1_dir)?;
    fs::create_dir_all(&v2_dir)?;
    fs::create_dir_all(&v3_dir)?;
    fs::create_dir_all(&data_dir)?;

    fs::write(v1_dir.join("main.mo"), force_purge_program("v1", true))?;
    fs::write(v2_dir.join("main.mo"), force_purge_program("v2", false))?;
    fs::write(v3_dir.join("main.mo"), force_purge_program("v3", false))?;

    let admin_socket = dir.path().join("admin.sock");
    let ready_file = dir.path().join("ready.json");

    let mut serve = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                v1_dir.join("main.mo").to_str().ok_or("v1 path")?,
                "--data",
                data_dir.to_str().ok_or("data path")?,
                "--port",
                "0",
                "--bind",
                "127.0.0.1",
                "--admin-socket",
                admin_socket.to_str().ok_or("sock path")?,
                "--ready-file",
                ready_file.to_str().ok_or("ready path")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );

    let port = wait_for_ready_port(&ready_file, &mut serve)?;
    let _ = wait_for_http_prefix(port, "/ver", "v1")?;
    let (ast, abody) = http_get_text(port, "/audit")?;
    assert_eq!(ast, 200);
    let stubborn_pid = abody
        .split('|')
        .next()
        .filter(|s| s.starts_with("ProcessId("))
        .ok_or_else(|| format!("missing stubborn pid in {abody}"))?
        .to_string();
    let stubborn_short = format!(
        "p{}",
        stubborn_pid
            .chars()
            .filter(char::is_ascii_digit)
            .collect::<String>()
    );

    let push2 = Command::new(mo_bin())
        .args([
            "push",
            v2_dir.join("main.mo").to_str().ok_or("v2 path")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock path")?,
        ])
        .output()?;
    assert!(
        push2.status.success(),
        "push v2 failed: stdout={} stderr={}",
        String::from_utf8_lossy(&push2.stdout),
        String::from_utf8_lossy(&push2.stderr)
    );
    let _ = wait_for_http_prefix(port, "/ver", "v2")?;
    thread::sleep(Duration::from_millis(120));

    let started = Instant::now();
    let push3_refused = Command::new(mo_bin())
        .args([
            "push",
            v3_dir.join("main.mo").to_str().ok_or("v3 path")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock path")?,
        ])
        .output()?;
    let elapsed = started.elapsed();
    assert!(
        !push3_refused.status.success(),
        "overlapping push without --force-purge must refuse while stubborn old process is pinned"
    );
    assert!(
        elapsed >= Duration::from_secs(4),
        "refusal must wait MO_LIMIT_UPGRADE_DRAIN_MS (~5s), elapsed={elapsed:?}"
    );
    let refusal_msg = format!(
        "{}{}",
        String::from_utf8_lossy(&push3_refused.stdout),
        String::from_utf8_lossy(&push3_refused.stderr)
    );
    assert!(
        refusal_msg.contains(&stubborn_short),
        "refusal must list pinned pid {stubborn_short}, got: {refusal_msg}"
    );
    let (vst, vbody) = http_get_text(port, "/ver")?;
    assert_eq!(vst, 200);
    assert_eq!(
        vbody, "v2",
        "current generation must remain v2 after refusal"
    );

    let push3_purge = Command::new(mo_bin())
        .args([
            "push",
            v3_dir.join("main.mo").to_str().ok_or("v3 path")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock path")?,
            "--force-purge",
        ])
        .output()?;
    assert!(
        push3_purge.status.success(),
        "push v3 --force-purge failed: stdout={} stderr={}",
        String::from_utf8_lossy(&push3_purge.stdout),
        String::from_utf8_lossy(&push3_purge.stderr)
    );
    let _ = wait_for_http_prefix(port, "/ver", "v3")?;

    let expected_audit = format!("{stubborn_pid}|{stubborn_pid}");
    let audit_after = wait_for_http_prefix(port, "/audit", &expected_audit)?;
    assert_eq!(
        audit_after, expected_audit,
        "watcher must observe Down(CodePurged) and record stubborn pid in durable Audit actor"
    );

    let exit = serve.terminate_and_wait()?;
    assert!(exit.success(), "mo serve should exit 0 on SIGTERM");
    Ok(())
}

#[test]
fn hybrid_admin_socket_refuses_regular_file_and_preserves_contents() -> TestResult<()> {
    let tmp = TempDir::new("mo-hybrid-admin-clobber")?;
    let app_dir = tmp.path().join("app");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&app_dir)?;
    fs::create_dir_all(&data_dir)?;
    fs::write(
        app_dir.join("main.mo"),
        r#"module Main
struct State
  n: Int
end
durable actor Store
  state State = State(n: 0)
  calls get
end
fn get(s: State, _t: Time) : Int
  s.n
end
fn main(_store: Store) : Int
  0
end
"#,
    )?;
    let regular_file = tmp.path().join("precious.txt");
    fs::write(&regular_file, b"keep-me-intact")?;
    let out = Command::new(mo_bin())
        .args([
            "serve",
            "--port",
            "0",
            "--data",
            data_dir.to_str().ok_or("data")?,
            "--admin-socket",
            regular_file.to_str().ok_or("regular")?,
            app_dir.join("main.mo").to_str().ok_or("main")?,
        ])
        .output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && stderr.contains("E1409"),
        "hybrid admin socket must refuse regular file with E1409, stderr={stderr}"
    );
    assert_eq!(fs::read(&regular_file)?, b"keep-me-intact");
    Ok(())
}

#[test]
fn rehearse_cli_accepts_mo_source_files_directly() -> TestResult<()> {
    let tmp = TempDir::new("mo-rehearse-mo-cli")?;
    let v1_dir = tmp.path().join("v1");
    let v2_dir = tmp.path().join("v2");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&v1_dir)?;
    fs::create_dir_all(&v2_dir)?;
    fs::create_dir_all(&data_dir)?;

    let v1_path = v1_dir.join("main.mo");
    let v2_path = v2_dir.join("main.mo");
    fs::write(
        &v1_path,
        "module Main\nstruct State\n  n: Int\nend\ndurable actor Main\n  state State = State(n: 5)\n  calls get\nend\nfn get(s: State, _t: Time) : Int\n  s.n\nend\n",
    )?;
    fs::write(
        &v2_path,
        "module Main\nstruct State\n  n: Int\nend\ndurable actor Main\n  state State = State(n: 5)\n  calls get\nend\nfn get(s: State, _t: Time) : Int\n  s.n + 1\nend\n",
    )?;

    let admin_sock = tmp.path().join("admin.sock");
    let ready_file = tmp.path().join("ready.json");
    let mut serve = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                "--port",
                "0",
                "--data",
                data_dir.to_str().ok_or("data")?,
                "--admin-socket",
                admin_sock.to_str().ok_or("sock")?,
                "--ready-file",
                ready_file.to_str().ok_or("ready")?,
                v1_path.to_str().ok_or("v1")?,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let _port = wait_for_ready_port(&ready_file, &mut serve)?;

    let export_path = tmp.path().join("state.moexport");
    let fetch = Command::new(mo_bin())
        .args([
            "fetch",
            "--export",
            "state",
            "--admin-socket",
            admin_sock.to_str().ok_or("sock")?,
            "--out",
            export_path.to_str().ok_or("export")?,
        ])
        .output()?;
    assert!(
        fetch.status.success(),
        "mo fetch failed: stderr={}",
        String::from_utf8_lossy(&fetch.stderr)
    );
    let _ = serve.terminate_and_wait()?;

    let rehearse = Command::new(mo_bin())
        .args([
            "rehearse",
            "--artifact",
            export_path.to_str().ok_or("export")?,
            "--old-bundle",
            v1_path.to_str().ok_or("v1")?,
            "--candidate",
            v2_path.to_str().ok_or("v2")?,
        ])
        .output()?;
    assert!(
        rehearse.status.success(),
        "mo rehearse with .mo files failed: stdout={} stderr={}",
        String::from_utf8_lossy(&rehearse.stdout),
        String::from_utf8_lossy(&rehearse.stderr)
    );
    assert!(
        String::from_utf8_lossy(&rehearse.stdout).contains("rehearsal would be accepted"),
        "stdout={}",
        String::from_utf8_lossy(&rehearse.stdout)
    );
    Ok(())
}

#[test]
fn rewind_exits_nonzero_on_diverged_trace() -> TestResult<()> {
    let tmp = TempDir::new("mo-rewind-diverged")?;
    let prog = tmp.path().join("main.mo");
    fs::write(
        &prog,
        "module Main\nfn main(files: ReadFiles) : Int\n  t = files.read_text(\"a.txt\").ok or \"\"\n  if t == \"hello\"\n    _ = files.read_text(\"b.txt\").ok\n    0\n  else\n    1\n  end\nend\n",
    )?;
    fs::write(tmp.path().join("a.txt"), "hello")?;
    fs::write(tmp.path().join("b.txt"), "world")?;
    let trace_path = tmp.path().join("run.motrace");
    let rec = Command::new(mo_bin())
        .args([
            "run",
            "--record",
            trace_path.to_str().ok_or("trace")?,
            "--root",
            tmp.path().to_str().ok_or("root")?,
            prog.to_str().ok_or("prog")?,
        ])
        .output()?;
    assert!(rec.status.success(), "record failed: {:?}", rec);

    let mut raw = fs::read(&trace_path)?;
    let needle = b"hello";
    let pos = raw
        .windows(needle.len())
        .rposition(|w| w == needle)
        .ok_or("needle not found in trace")?;
    raw[pos] = b'X';
    let flipped = tmp.path().join("flipped.motrace");
    fs::write(&flipped, raw)?;

    let rewind = Command::new(mo_bin())
        .args(["rewind", flipped.to_str().ok_or("flipped")?])
        .output()?;
    assert!(
        !rewind.status.success(),
        "mo rewind must fail on diverged trace: stdout={} stderr={}",
        String::from_utf8_lossy(&rewind.stdout),
        String::from_utf8_lossy(&rewind.stderr)
    );
    assert!(
        String::from_utf8_lossy(&rewind.stderr).contains("trace replay diverged"),
        "stderr={}",
        String::from_utf8_lossy(&rewind.stderr)
    );
    Ok(())
}

fn job_pool_upgrade_program(version: &str) -> String {
    format!(
        r##"module Main
use HttpServer
use JobPool
use Web
use Process
use Supervisor

struct AuditState
  jobs: List(Text)
  sup_stops: Int
end

durable actor Audit
  state AuditState = AuditState(jobs: [], sup_stops: 0)
  calls record_job, record_sup_stop, report
end

fn record_job(s: AuditState, _t: Time, tag: Text) : (AuditState, Unit)
  var next = s
  next.jobs = s.jobs.append(tag)
  (next, Unit)
end

fn record_sup_stop(s: AuditState, _t: Time) : (AuditState, Unit)
  var next = s
  next.sup_stops = s.sup_stops + 1
  (next, Unit)
end

fn report(s: AuditState, _t: Time) : Text
  "#{{s.sup_stops}}|#{{s.jobs.join(",")}}"
end

struct JobReq
  id: Text
  slow: Bool
end

struct App
  audit: Audit
  pool: JobPool.JobPool(JobReq)
end

fn sup_worker_loop(inbox: Mailbox(Unit), audit: Audit, ready: Pid(Unit)) : Unit
  case inbox.trap_exits(true)
    Ok(_): Unit
    Error(_): Unit
  end
  case ready.send(Unit)
    Ok(_): Unit
    Error(_): Unit
  end
  var running = true
  while running
    case inbox.receive_signal(5.seconds)
      Ok(Process.Exit(from: _, reason: _)):
        audit.record_sup_stop
        running = false
      Error(Process.Closed): running = false
      else: Unit
    end
  end
  inbox.close
end

fn main(http: HttpServer, procs: Processes, clock: Clock, env: Env, audit: Audit)
  port = case env.get("MO_PORT")
    Some(s): s.to_int or 0
    None: 0
  end
  pool = JobPool.start[JobReq, (Audit, Clock)](
    procs,
    (audit, clock),
    4,
    fn(ctx, job)
      if job.slow
        ctx.1.sleep(150.milliseconds)
      end
      ctx.0.record_job("{version}:#{{job.id}}")
    end
  ) or stop "job_pool_start"
  sup_spec = Supervisor.spec[Audit](
    Supervisor.OneForOne,
    4,
    10.seconds,
    [
      Supervisor.child[Audit](
        "bg-worker",
        Supervisor.Permanent,
        2.seconds,
        fn(p, a)
          (ready_pid, ready_mb) = try Processes.open_mailbox[Unit](p, 1)
          pid = try Process.spawn[Unit](p, fn(mb) sup_worker_loop(mb, a, ready_pid) end)
          case ready_mb.receive(5.seconds)
            Ok(_): Unit
            Error(_): Unit
          end
          ready_mb.close
          Ok(pid.id)
        end
      )
    ]
  )
  _ = Supervisor.start[Audit](procs, audit, sup_spec) or stop "supervisor_start"
  listener = HttpServer.listen(http, HttpServer.config("127.0.0.1", port)) or stop "listen"
  router = Web.new[App]().get("/ver", fn(_a, _w)
    HttpServer.text(200, "{version}")
  end).get("/enqueue", fn(a, w)
    id = Web.query_text(w, "id").ok or "0"
    slow = (Web.query_text(w, "slow").ok or "0") == "1"
    case JobPool.enqueue(a.pool, JobReq(id: id, slow: slow))
      Ok(_): HttpServer.text(200, "queued:{version}:#{{id}}")
      Error(_): HttpServer.text(503, "queue-closed")
    end
  end).get("/report", fn(a, _w)
    HttpServer.text(200, a.audit.report)
  end)
  case Web.serve(router, App(audit: audit, pool: pool), listener, procs)
    Ok(_): Unit
    Error(_): Unit
  end
end
"##
    )
}

fn run_live_three_gen_pool_and_supervisor_push(
    schedulers: Option<usize>,
    engine: Engine,
) -> TestResult<()> {
    let dir = TempDir::new("live-pool-3gen")?;
    let v1_dir = dir.path().join("v1");
    let v2_dir = dir.path().join("v2");
    let v3_dir = dir.path().join("v3");
    let data_dir = dir.path().join("data");
    fs::create_dir_all(&v1_dir)?;
    fs::create_dir_all(&v2_dir)?;
    fs::create_dir_all(&v3_dir)?;
    fs::create_dir_all(&data_dir)?;

    fs::write(v1_dir.join("main.mo"), job_pool_upgrade_program("v1"))?;
    fs::write(v2_dir.join("main.mo"), job_pool_upgrade_program("v2"))?;
    fs::write(v3_dir.join("main.mo"), job_pool_upgrade_program("v3"))?;

    let admin_socket = dir.path().join("admin.sock");
    let ready_file = dir.path().join("ready.json");

    let mut cmd = Command::new(mo_bin());
    cmd.args([
        "serve",
        v1_dir.join("main.mo").to_str().ok_or("v1 path")?,
        "--data",
        data_dir.to_str().ok_or("data path")?,
        "--port",
        "0",
        "--bind",
        "127.0.0.1",
        "--admin-socket",
        admin_socket.to_str().ok_or("sock path")?,
        "--ready-file",
        ready_file.to_str().ok_or("ready path")?,
        "--unconfined",
    ]);
    if let Some(n) = schedulers {
        cmd.args(["--schedulers", &n.to_string()]);
    }
    cmd.args(["--engine", &engine.to_string()]);
    let mut serve = ChildGuard::new(cmd.stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?);
    let port = wait_for_ready_port(&ready_file, &mut serve)?;
    let _ = wait_for_http_prefix(port, "/ver", "v1")?;

    for i in 1..=6 {
        let slow = if i == 6 { "1" } else { "0" };
        let (st, body) = http_get_text(port, &format!("/enqueue?id={i}&slow={slow}"))?;
        assert_eq!(st, 200, "v1 enqueue {i} failed: {body}");
        assert_eq!(body, format!("queued:v1:{i}"));
    }

    let push2 = Command::new(mo_bin())
        .args([
            "push",
            v2_dir.join("main.mo").to_str().ok_or("v2 path")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock path")?,
        ])
        .output()?;
    assert!(
        push2.status.success(),
        "push v2 without --force-purge failed: stdout={} stderr={}",
        String::from_utf8_lossy(&push2.stdout),
        String::from_utf8_lossy(&push2.stderr)
    );
    let _ = wait_for_http_prefix(port, "/ver", "v2")?;
    let (handoff_st, handoff_body) = http_get_text(port, "/enqueue?id=handoff&slow=0")?;
    assert_eq!(
        handoff_st, 200,
        "immediate post-push enqueue must never fail during listener handoff: {handoff_body}"
    );
    assert!(
        handoff_body == "queued:v1:handoff" || handoff_body == "queued:v2:handoff",
        "unexpected handoff enqueue response: {handoff_body}"
    );
    let expected_handoff_tag = handoff_body
        .strip_prefix("queued:")
        .ok_or("missing queued prefix")?
        .to_string();
    thread::sleep(Duration::from_millis(120));

    for i in 1..=6 {
        let slow = if i == 6 { "1" } else { "0" };
        let (st, body) = http_get_text(port, &format!("/enqueue?id={i}&slow={slow}"))?;
        assert_eq!(st, 200, "v2 enqueue {i} failed: {body}");
        assert_eq!(body, format!("queued:v2:{i}"));
    }

    let push3 = Command::new(mo_bin())
        .args([
            "push",
            v3_dir.join("main.mo").to_str().ok_or("v3 path")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock path")?,
        ])
        .output()?;
    assert!(
        push3.status.success(),
        "push v3 without --force-purge failed: stdout={} stderr={}",
        String::from_utf8_lossy(&push3.stdout),
        String::from_utf8_lossy(&push3.stderr)
    );
    let _ = wait_for_http_prefix(port, "/ver", "v3")?;
    thread::sleep(Duration::from_millis(120));

    for i in 1..=4 {
        let (st, body) = http_get_text(port, &format!("/enqueue?id={i}&slow=0"))?;
        assert_eq!(st, 200, "v3 enqueue {i} failed: {body}");
        assert_eq!(body, format!("queued:v3:{i}"));
    }

    let deadline = Instant::now() + TIMEOUT;
    let mut final_report = String::new();
    while Instant::now() < deadline {
        let (st, body) = http_get_text(port, "/report")?;
        assert_eq!(st, 200);
        final_report = body;
        let Some((stops_str, jobs_str)) = final_report.split_once('|') else {
            thread::sleep(Duration::from_millis(25));
            continue;
        };
        let stops: usize = stops_str.parse().unwrap_or(0);
        let jobs: Vec<&str> = jobs_str.split(',').filter(|s| !s.is_empty()).collect();
        if stops >= 2 && jobs.len() >= 17 {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    let (stops_str, jobs_str) = final_report
        .split_once('|')
        .ok_or_else(|| format!("bad report: {final_report}"))?;
    let stops: usize = stops_str.parse()?;
    assert_eq!(
        stops, 2,
        "both v1 and v2 supervisors must gracefully stop their workers: {final_report}"
    );
    let jobs: Vec<&str> = jobs_str.split(',').filter(|s| !s.is_empty()).collect();
    assert_eq!(
        jobs.len(),
        17,
        "all 17 jobs across v1(6), handoff(1), v2(6), v3(4) must complete without loss: {final_report}"
    );
    assert!(
        jobs.contains(&expected_handoff_tag.as_str()),
        "missing handoff job {expected_handoff_tag} in {final_report}"
    );
    for i in 1..=6 {
        assert!(
            jobs.contains(&format!("v1:{i}").as_str()),
            "missing v1:{i} in {final_report}"
        );
        assert!(
            jobs.contains(&format!("v2:{i}").as_str()),
            "missing v2:{i} in {final_report}"
        );
    }
    for i in 1..=4 {
        assert!(
            jobs.contains(&format!("v3:{i}").as_str()),
            "missing v3:{i} in {final_report}"
        );
    }

    let exit = serve.terminate_and_wait()?;
    assert!(exit.success(), "mo serve should exit 0 on SIGTERM");
    Ok(())
}

#[test]
fn live_mo_serve_three_generations_job_pool_and_supervisor_without_force_purge() -> TestResult<()> {
    run_live_three_gen_pool_and_supervisor_push(Some(4), Engine::Vm)?;
    run_live_three_gen_pool_and_supervisor_push(Some(1), Engine::Vm)?;
    Ok(())
}

#[test]
fn live_mo_serve_jit_three_generations_job_pool_and_supervisor_without_force_purge()
-> TestResult<()> {
    if Engine::Jit.is_available() {
        run_live_three_gen_pool_and_supervisor_push(Some(4), Engine::Jit)?;
    }
    Ok(())
}

fn pubsub_schema_change_program(version: &str, event_decl: &str, start_broker: bool) -> String {
    let pubsub_use = if start_broker { "use PubSub\n" } else { "" };
    let broker_stmt = if start_broker {
        "  _ = PubSub.start[Event](procs) or stop \"pubsub\"\n"
    } else {
        ""
    };
    format!(
        r##"module Main
use HttpServer
{pubsub_use}use Web

{event_decl}

struct State
  n: Int
end

durable actor Ping
  state State = State(n: 0)
  calls get
end

fn get(s: State, _t: Time) : Int
  s.n
end

fn main(http: HttpServer, procs: Processes, env: Env, _ping: Ping)
  port = case env.get("MO_PORT")
    Some(s): s.to_int or 0
    None: 0
  end
{broker_stmt}  listener = HttpServer.listen(http, HttpServer.config("127.0.0.1", port)) or stop "listen"
  router = Web.new[Unit]().get("/ver", fn(_u, _w)
    HttpServer.text(200, "{version}")
  end)
  case Web.serve(router, Unit, listener, procs)
    Ok(_): Unit
    Error(_): Unit
  end
end
"##
    )
}

#[test]
fn live_mo_serve_pubsub_incompatible_schema_exits_cleanly_on_push() -> TestResult<()> {
    let dir = TempDir::new("live-pubsub-schema")?;
    let v1_dir = dir.path().join("v1");
    let v2_dir = dir.path().join("v2");
    let v3_dir = dir.path().join("v3");
    let data_dir = dir.path().join("data");
    fs::create_dir_all(&v1_dir)?;
    fs::create_dir_all(&v2_dir)?;
    fs::create_dir_all(&v3_dir)?;
    fs::create_dir_all(&data_dir)?;

    fs::write(
        v1_dir.join("main.mo"),
        pubsub_schema_change_program("v1", "struct Event\n  a: Int\nend", true),
    )?;
    fs::write(
        v2_dir.join("main.mo"),
        pubsub_schema_change_program("v2", "struct Event\n  a: Int\n  b: Text\nend", true),
    )?;
    fs::write(
        v3_dir.join("main.mo"),
        pubsub_schema_change_program("v3", "struct Event\n  a: Int\n  b: Text\nend", false),
    )?;

    let admin_socket = dir.path().join("admin.sock");
    let ready_file = dir.path().join("ready.json");
    let mut serve = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                v1_dir.join("main.mo").to_str().ok_or("v1 path")?,
                "--data",
                data_dir.to_str().ok_or("data path")?,
                "--port",
                "0",
                "--bind",
                "127.0.0.1",
                "--admin-socket",
                admin_socket.to_str().ok_or("sock path")?,
                "--ready-file",
                ready_file.to_str().ok_or("ready path")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let port = wait_for_ready_port(&ready_file, &mut serve)?;
    let _ = wait_for_http_prefix(port, "/ver", "v1")?;

    let push2 = Command::new(mo_bin())
        .args([
            "push",
            v2_dir.join("main.mo").to_str().ok_or("v2 path")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock path")?,
        ])
        .output()?;
    assert!(
        push2.status.success(),
        "push v2 failed: stdout={} stderr={}",
        String::from_utf8_lossy(&push2.stdout),
        String::from_utf8_lossy(&push2.stderr)
    );
    let _ = wait_for_http_prefix(port, "/ver", "v2")?;

    let push3 = Command::new(mo_bin())
        .args([
            "push",
            v3_dir.join("main.mo").to_str().ok_or("v3 path")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock path")?,
        ])
        .output()?;
    assert!(
        push3.status.success(),
        "push v3 without --force-purge must succeed after incompatible PubSub swap error: stdout={} stderr={}",
        String::from_utf8_lossy(&push3.stdout),
        String::from_utf8_lossy(&push3.stderr)
    );
    let _ = wait_for_http_prefix(port, "/ver", "v3")?;

    let exit = serve.terminate_and_wait()?;
    assert!(exit.success(), "mo serve should exit 0 on SIGTERM");
    Ok(())
}

#[test]
fn vopr_sim_code_swaps_keeps_http_supervisor_and_job_pool_alive() -> TestResult<()> {
    let dir = TempDir::new("sim-code-swaps-stdlib")?;
    let prog = dir.path().join("main.mo");
    fs::write(
        &prog,
        r##"module Main
use HttpServer
use JobPool
use Web
use Process
use Supervisor

test "HttpServer, Supervisor, and JobPool ignore single-generation simulated CodeSwap"
  procs = Processes.simulated(11)
  http = HttpServer.fake()

  (done_pid, done_mb) = Processes.open_mailbox[Int](procs, 16) or stop "done"
  pool = JobPool.start[Int, Pid(Int)](
    procs,
    done_pid,
    2,
    fn(sink, n)
      case sink.send(n)
        Ok(_): Unit
        Error(_): Unit
      end
    end
  ) or stop "pool"

  sup_spec = Supervisor.spec[Unit](
    Supervisor.OneForOne,
    2,
    5.seconds,
    [
      Supervisor.child[Unit](
        "idle",
        Supervisor.Permanent,
        200.milliseconds,
        fn(p, _u)
          pid = try Process.spawn[Unit](
            p,
            fn(mb)
              case mb.trap_exits(true)
                Ok(_): Unit
                Error(_): Unit
              end
              var alive = true
              while alive
                case mb.receive_signal(1.second)
                  Ok(Process.CodeSwap): Unit
                  Ok(Process.Exit(from: _, reason: _)): alive = false
                  Error(Process.Closed): alive = false
                  else: Unit
                end
              end
              mb.close
            end
          )
          Ok(pid.id)
        end
      )
    ]
  )
  sup = Supervisor.start[Unit](procs, Unit, sup_spec) or stop "sup"

  router = Web.new[Unit]().get("/ok", fn(_u, _w)
    HttpServer.text(200, "alive")
  end)
  (port, srv) = Web.start(router, Unit, http, procs, HttpServer.config("127.0.0.1", 8099)) or
    stop "start"

  for i in 1..6
    assert JobPool.enqueue(pool, i) == Ok(Unit)
    (st, _, reader) = http.open_fake(port, "GET", "/ok", [], [], "".bytes, 2.seconds) or stop "http"
    assert st == 200
    body = HttpServer.read_all_chunks(reader, 2.seconds) or stop "body"
    assert body.decode_utf8 == Some("alive")
    assert procs.alive?(sup.id)
  end

  assert JobPool.drain(procs, pool, 5.seconds)
  var got: List(Int) = []
  for _ in 1..6
    got = got.append(done_mb.receive(1.second) or stop "job result")
  end
  assert got.sort == [1, 2, 3, 4, 5]

  assert HttpServer.shutdown(procs, srv, 2.seconds)
  assert procs.stop_process(sup.id, 2.seconds) is Ok(_)
  _ = JobPool.shutdown(procs, pool)
  done_mb.close
end
"##,
    )?;

    let out = Command::new(mo_bin())
        .args([
            "test",
            "--sim",
            "--sim-code-swaps",
            "--seed",
            "1",
            "--sim-runs",
            "20",
            prog.to_str().ok_or("prog")?,
        ])
        .output()?;
    assert!(
        out.status.success(),
        "sim-code-swaps stdlib test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn long_accept_http_program(version: &str) -> String {
    format!(
        r##"module Main
use HttpServer
use Process

struct State
  n: Int
end

durable actor Ping
  state State = State(n: 0)
  calls get
end

fn get(s: State, _t: Time) : Int
  s.n
end

fn handle_ex(ex: HttpServer.Exchange) : Unit
  case HttpServer.request(ex)
    Ok(_):
      case HttpServer.respond(ex, HttpServer.text(200, "{version}"))
        Ok(_): Unit
        Error(_): Unit
      end
    Error(_): Unit
  end
end

fn main(http: HttpServer, procs: Processes, env: Env, _ping: Ping)
  port_text = env.get("MO_TEST_PORT") or "0"
  port = port_text.to_int or 0
  listener = HttpServer.listen(http, HttpServer.config("127.0.0.1", port)) or stop "listen"
  while not Process.code_upgraded?(procs)
    case listener.accept_spawn(procs, 10.seconds, handle_ex)
      Ok(_): Unit
      Error(HttpServer.TimedOut): Unit
      Error(HttpServer.TooManyConnections): Unit
      Error(HttpServer.ConnectionClosed): return Unit
      Error(_): return Unit
    end
  end
end
"##
    )
}

#[test]
fn live_mo_serve_wakes_old_http_accept_immediately_on_upgrade() -> TestResult<()> {
    let dir = TempDir::new("http-accept-upgrade-wake")?;
    let v1_dir = dir.path().join("v1");
    let v2_dir = dir.path().join("v2");
    let v3_dir = dir.path().join("v3");
    let data_dir = dir.path().join("data");
    fs::create_dir_all(&v1_dir)?;
    fs::create_dir_all(&v2_dir)?;
    fs::create_dir_all(&v3_dir)?;
    fs::create_dir_all(&data_dir)?;
    fs::write(v1_dir.join("main.mo"), long_accept_http_program("v1"))?;
    fs::write(v2_dir.join("main.mo"), long_accept_http_program("v2"))?;
    fs::write(v3_dir.join("main.mo"), long_accept_http_program("v3"))?;

    let admin_socket = dir.path().join("admin.sock");
    let ready_file = dir.path().join("ready.json");
    let mut cmd = Command::new(mo_bin());
    cmd.args([
        "serve",
        v1_dir.join("main.mo").to_str().ok_or("v1 path")?,
        "--data",
        data_dir.to_str().ok_or("data path")?,
        "--bind",
        "127.0.0.1",
        "--port",
        "0",
        "--schedulers",
        "2",
        "--admin-socket",
        admin_socket.to_str().ok_or("sock path")?,
        "--ready-file",
        ready_file.to_str().ok_or("ready path")?,
    ]);
    cmd.env("MO_TEST_PORT", "0");
    let mut serve = ChildGuard(Some(cmd.spawn()?));
    let port = wait_for_ready_port(&ready_file, &mut serve)?;
    let _ = wait_for_http_prefix(port, "/ver", "v1")?;

    let push2 = Command::new(mo_bin())
        .args([
            "push",
            v2_dir.join("main.mo").to_str().ok_or("v2 path")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock path")?,
        ])
        .output()?;
    assert!(
        push2.status.success(),
        "push v2 failed: stdout={} stderr={}",
        String::from_utf8_lossy(&push2.stdout),
        String::from_utf8_lossy(&push2.stderr)
    );

    let push3 = Command::new(mo_bin())
        .args([
            "push",
            v3_dir.join("main.mo").to_str().ok_or("v3 path")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock path")?,
        ])
        .output()?;
    assert!(
        push3.status.success(),
        "push v3 without --force-purge must succeed when v1 waited on a 10s HttpAccept: stdout={} stderr={}",
        String::from_utf8_lossy(&push3.stdout),
        String::from_utf8_lossy(&push3.stderr)
    );
    let _ = wait_for_http_prefix(port, "/ver", "v3")?;

    let exit = serve.terminate_and_wait()?;
    assert!(exit.success(), "mo serve should exit 0 on SIGTERM");
    Ok(())
}

#[test]
fn live_mo_serve_refuses_breaking_actor_rpc_abi_and_allows_expand_contract() -> TestResult<()> {
    let dir = TempDir::new("hybrid-actor-abi-guard")?;
    let v1_dir = dir.path().join("v1");
    let bad_schema_dir = dir.path().join("bad-schema");
    let bad_remove_dir = dir.path().join("bad-remove");
    let bad_mut_dir = dir.path().join("bad-mut");
    let v2_dir = dir.path().join("v2-expand");
    let v3_dir = dir.path().join("v3-contract");
    let data_dir = dir.path().join("data");
    for d in [
        &v1_dir,
        &bad_schema_dir,
        &bad_remove_dir,
        &bad_mut_dir,
        &v2_dir,
        &v3_dir,
        &data_dir,
    ] {
        fs::create_dir_all(d)?;
    }

    fs::write(
        v1_dir.join("main.mo"),
        r##"module Main
use HttpServer
use Web

struct LedgerState
  count: Int
end

struct StatusV1
  count: Int
end

durable actor Ledger
  state LedgerState = LedgerState(count: 1)
  calls status
end

fn status(s: LedgerState, _t: Time) : StatusV1
  StatusV1(count: s.count)
end

fn main(http: HttpServer, procs: Processes, env: Env, ledger: Ledger)
  port_text = env.get("MO_TEST_PORT") or "0"
  port = port_text.to_int or 0
  router = Web.new[Ledger]().get("/status", fn(l, _w)
    st = l.status
    HttpServer.text(200, "v1:#{st.count}")
  end)
  listener = HttpServer.listen(http, HttpServer.config("127.0.0.1", port)) or stop "listen"
  case Web.serve(router, ledger, listener, procs)
    Ok(_): Unit
    Error(_): Unit
  end
end
"##,
    )?;

    fs::write(
        bad_schema_dir.join("main.mo"),
        r##"module Main
use HttpServer
use Web

struct LedgerState
  count: Int
end

struct StatusV1
  count: Int
  tag: Text
end

durable actor Ledger
  state LedgerState = LedgerState(count: 1)
  calls status
end

fn status(s: LedgerState, _t: Time) : StatusV1
  StatusV1(count: s.count, tag: "broken")
end

fn main(http: HttpServer, procs: Processes, env: Env, ledger: Ledger)
  port_text = env.get("MO_TEST_PORT") or "0"
  port = port_text.to_int or 0
  router = Web.new[Ledger]().get("/status", fn(l, _w)
    st = l.status
    HttpServer.text(200, "bad:#{st.count}:#{st.tag}")
  end)
  listener = HttpServer.listen(http, HttpServer.config("127.0.0.1", port)) or stop "listen"
  case Web.serve(router, ledger, listener, procs)
    Ok(_): Unit
    Error(_): Unit
  end
end
"##,
    )?;

    fs::write(
        bad_remove_dir.join("main.mo"),
        r##"module Main
use HttpServer
use Web

struct LedgerState
  count: Int
end

struct StatusV2
  count: Int
  tag: Text
end

durable actor Ledger
  state LedgerState = LedgerState(count: 1)
  calls status_v2
end

fn status_v2(s: LedgerState, _t: Time) : StatusV2
  StatusV2(count: s.count, tag: "v2")
end

fn main(http: HttpServer, procs: Processes, env: Env, ledger: Ledger)
  port_text = env.get("MO_TEST_PORT") or "0"
  port = port_text.to_int or 0
  router = Web.new[Ledger]().get("/status", fn(l, _w)
    st = l.status_v2
    HttpServer.text(200, "bad-rem:#{st.count}:#{st.tag}")
  end)
  listener = HttpServer.listen(http, HttpServer.config("127.0.0.1", port)) or stop "listen"
  case Web.serve(router, ledger, listener, procs)
    Ok(_): Unit
    Error(_): Unit
  end
end
"##,
    )?;

    fs::write(
        bad_mut_dir.join("main.mo"),
        r##"module Main
use HttpServer
use Web

struct LedgerState
  count: Int
end

struct StatusV1
  count: Int
end

durable actor Ledger
  state LedgerState = LedgerState(count: 1)
  calls status
end

fn status(s: LedgerState, _t: Time) : (LedgerState, StatusV1)
  (LedgerState(count: s.count + 1), StatusV1(count: s.count + 1))
end

fn main(http: HttpServer, procs: Processes, env: Env, ledger: Ledger)
  port_text = env.get("MO_TEST_PORT") or "0"
  port = port_text.to_int or 0
  router = Web.new[Ledger]().get("/status", fn(l, _w)
    st = l.status
    HttpServer.text(200, "bad-mut:#{st.count}")
  end)
  listener = HttpServer.listen(http, HttpServer.config("127.0.0.1", port)) or stop "listen"
  case Web.serve(router, ledger, listener, procs)
    Ok(_): Unit
    Error(_): Unit
  end
end
"##,
    )?;

    fs::write(
        v2_dir.join("main.mo"),
        r##"module Main
use HttpServer
use Web

struct LedgerState
  count: Int
end

struct StatusV1
  count: Int
end

struct StatusV2
  count: Int
  tag: Text
end

durable actor Ledger
  state LedgerState = LedgerState(count: 1)
  calls status, status_v2
end

fn status(s: LedgerState, _t: Time) : StatusV1
  StatusV1(count: s.count)
end

fn status_v2(s: LedgerState, _t: Time) : StatusV2
  StatusV2(count: s.count, tag: "v2")
end

fn main(http: HttpServer, procs: Processes, env: Env, ledger: Ledger)
  port_text = env.get("MO_TEST_PORT") or "0"
  port = port_text.to_int or 0
  router = Web.new[Ledger]().get("/status", fn(l, _w)
    st = l.status_v2
    HttpServer.text(200, "v2:#{st.count}:#{st.tag}")
  end)
  listener = HttpServer.listen(http, HttpServer.config("127.0.0.1", port)) or stop "listen"
  case Web.serve(router, ledger, listener, procs)
    Ok(_): Unit
    Error(_): Unit
  end
end
"##,
    )?;

    fs::write(
        v3_dir.join("main.mo"),
        r##"module Main
use HttpServer
use Web

struct LedgerState
  count: Int
end

struct StatusV2
  count: Int
  tag: Text
end

durable actor Ledger
  state LedgerState = LedgerState(count: 1)
  calls status_v2
end

fn status_v2(s: LedgerState, _t: Time) : StatusV2
  StatusV2(count: s.count, tag: "v3")
end

fn main(http: HttpServer, procs: Processes, env: Env, ledger: Ledger)
  port_text = env.get("MO_TEST_PORT") or "0"
  port = port_text.to_int or 0
  router = Web.new[Ledger]().get("/status", fn(l, _w)
    st = l.status_v2
    HttpServer.text(200, "v3:#{st.count}:#{st.tag}")
  end)
  listener = HttpServer.listen(http, HttpServer.config("127.0.0.1", port)) or stop "listen"
  case Web.serve(router, ledger, listener, procs)
    Ok(_): Unit
    Error(_): Unit
  end
end
"##,
    )?;

    let admin_socket = dir.path().join("admin.sock");
    let ready_file = dir.path().join("ready.json");
    let mut cmd = Command::new(mo_bin());
    cmd.args([
        "serve",
        v1_dir.join("main.mo").to_str().ok_or("v1 path")?,
        "--data",
        data_dir.to_str().ok_or("data path")?,
        "--bind",
        "127.0.0.1",
        "--port",
        "0",
        "--schedulers",
        "2",
        "--admin-socket",
        admin_socket.to_str().ok_or("sock path")?,
        "--ready-file",
        ready_file.to_str().ok_or("ready path")?,
    ]);
    cmd.env("MO_TEST_PORT", "0");
    let mut serve = ChildGuard(Some(cmd.spawn()?));
    let port = wait_for_ready_port(&ready_file, &mut serve)?;
    let _ = wait_for_http_prefix(port, "/status", "v1:1")?;

    let push_bad_schema = Command::new(mo_bin())
        .args([
            "push",
            bad_schema_dir
                .join("main.mo")
                .to_str()
                .ok_or("bad schema")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock")?,
        ])
        .output()?;
    assert!(
        !push_bad_schema.status.success(),
        "in-place return-struct ABI break must be refused live"
    );
    let err_schema = String::from_utf8_lossy(&push_bad_schema.stderr);
    assert!(
        err_schema.contains("Ledger")
            && err_schema.contains("status")
            && err_schema.contains("expand-contract"),
        "expected actionable ABI refusal, got: {err_schema}"
    );
    let _ = wait_for_http_prefix(port, "/status", "v1:1")?;

    let push_bad_remove = Command::new(mo_bin())
        .args([
            "push",
            bad_remove_dir
                .join("main.mo")
                .to_str()
                .ok_or("bad remove")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock")?,
        ])
        .output()?;
    assert!(
        !push_bad_remove.status.success(),
        "removing a tool still called by active generation must be refused live"
    );
    let err_remove = String::from_utf8_lossy(&push_bad_remove.stderr);
    assert!(
        err_remove.contains("removed tool `status`"),
        "expected tool removal refusal, got: {err_remove}"
    );

    let push_bad_mut = Command::new(mo_bin())
        .args([
            "push",
            bad_mut_dir.join("main.mo").to_str().ok_or("bad mut")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock")?,
        ])
        .output()?;
    assert!(
        !push_bad_mut.status.success(),
        "changing read-only/mutating mode of a called tool must be refused live"
    );
    let err_mut = String::from_utf8_lossy(&push_bad_mut.stderr);
    assert!(
        err_mut.contains("changed read-only/mutating mode"),
        "expected mutability refusal, got: {err_mut}"
    );
    let _ = wait_for_http_prefix(port, "/status", "v1:1")?;

    let push_v2 = Command::new(mo_bin())
        .args([
            "push",
            v2_dir.join("main.mo").to_str().ok_or("v2")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock")?,
        ])
        .output()?;
    assert!(
        push_v2.status.success(),
        "expand push v2 must succeed: stdout={} stderr={}",
        String::from_utf8_lossy(&push_v2.stdout),
        String::from_utf8_lossy(&push_v2.stderr)
    );
    let _ = wait_for_http_prefix(port, "/status", "v2:1:v2")?;

    let push_v3 = Command::new(mo_bin())
        .args([
            "push",
            v3_dir.join("main.mo").to_str().ok_or("v3")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock")?,
        ])
        .output()?;
    assert!(
        push_v3.status.success(),
        "contract push v3 removing unused status tool must succeed: stdout={} stderr={}",
        String::from_utf8_lossy(&push_v3.stdout),
        String::from_utf8_lossy(&push_v3.stderr)
    );
    let _ = wait_for_http_prefix(port, "/status", "v3:1:v3")?;

    let exit = serve.terminate_and_wait()?;
    assert!(exit.success(), "mo serve should exit 0 on SIGTERM");
    Ok(())
}
