#![forbid(unsafe_code)]
#![cfg(unix)]

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use mo_bytecode::{FunctionKind, load};
use mo_host::HostContext;
use mo_vm::{
    ActorBackend, ActorCallReply, ActorReplySink, ControlledOutcome, Engine, Image, Limits,
    Process, UpgradableMainConfig, code_upgrade_channel,
};
use rustix::process::{Pid, Signal, kill_process};

const TIMEOUT: Duration = Duration::from_secs(25);
type TestResult<T> = Result<T, Box<dyn Error>>;
static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> std::io::Result<Self> {
        let seq = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("mo-{tag}-{}-{seq}", std::process::id()));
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

fn wait_for_ready_port(path: &Path, child: &mut ChildGuard) -> TestResult<u16> {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path)
            && let Some(port) = extract_json_u16(&text, "port")
            && port > 0
        {
            return Ok(port);
        }
        if let Some(ref mut proc) = child.0
            && let Some(status) = proc.try_wait()?
        {
            let mut err_text = String::new();
            if let Some(ref mut se) = proc.stderr {
                let _ = se.read_to_string(&mut err_text);
            }
            return Err(format!("mo serve exited early with status {status}: {err_text}").into());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err("timed out waiting for ready file".into())
}

fn http_get(port: u16, path: &str, timeout: Duration) -> TestResult<(u16, String)> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )?;
    stream.flush()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or("missing HTTP separator")?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or("malformed HTTP status line")?;
    Ok((status, body.to_string()))
}

enum FakeActorMsg {
    Call {
        tool_name: String,
        cancel: Arc<AtomicBool>,
        reply: ActorReplySink,
    },
    Stop,
}

struct QueuedSlowActor {
    tx: mpsc::Sender<FakeActorMsg>,
    mutations: Arc<AtomicU64>,
    slow_started: Arc<AtomicBool>,
    handle: std::sync::Mutex<Option<thread::JoinHandle<()>>>,
}

impl QueuedSlowActor {
    fn start(
        slow_delay: Duration,
        hang_delay: Duration,
        ok_text_bytes: Vec<u8>,
        result_type: u32,
        _mutate_reply_ty: u32,
    ) -> Arc<Self> {
        let (tx, rx) = mpsc::channel::<FakeActorMsg>();
        let mutations = Arc::new(AtomicU64::new(0));
        let slow_started = Arc::new(AtomicBool::new(false));
        let m_clone = Arc::clone(&mutations);
        let s_clone = Arc::clone(&slow_started);
        let handle = thread::spawn(move || {
            while let Ok(msg) = rx.recv() {
                match msg {
                    FakeActorMsg::Call {
                        tool_name,
                        cancel,
                        reply,
                    } => {
                        if cancel.load(Ordering::Acquire) {
                            continue;
                        }
                        if tool_name == "slow" {
                            s_clone.store(true, Ordering::Release);
                            thread::sleep(slow_delay);
                            reply.send(ActorCallReply::Ok {
                                bytes: ok_text_bytes.clone(),
                                result_type,
                            });
                        } else if tool_name == "hang" {
                            thread::sleep(hang_delay);
                            reply.send(ActorCallReply::Ok {
                                bytes: ok_text_bytes.clone(),
                                result_type,
                            });
                        } else if tool_name == "mutate" {
                            m_clone.fetch_add(1, Ordering::AcqRel);
                            reply.send(ActorCallReply::MutatingReply {
                                is_err: false,
                                bytes: ok_text_bytes.clone(),
                            });
                        } else {
                            reply.send(ActorCallReply::Ok {
                                bytes: ok_text_bytes.clone(),
                                result_type,
                            });
                        }
                    }
                    FakeActorMsg::Stop => break,
                }
            }
        });
        Arc::new(Self {
            tx,
            mutations,
            slow_started,
            handle: std::sync::Mutex::new(Some(handle)),
        })
    }

    fn shutdown(&self) {
        let _ = self.tx.send(FakeActorMsg::Stop);
        if let Some(h) = self
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = h.join();
        }
    }
}

impl ActorBackend for QueuedSlowActor {
    fn call(&self, _tool: u32, tool_name: &str, _encoded_args: Vec<Vec<u8>>) -> ActorCallReply {
        let (tx, rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(FakeActorMsg::Call {
                tool_name: tool_name.to_string(),
                cancel: Arc::new(AtomicBool::new(false)),
                reply: ActorReplySink::Channel(tx),
            })
            .is_err()
        {
            return ActorCallReply::Down;
        }
        rx.recv().unwrap_or(ActorCallReply::Down)
    }

    fn call_async(
        &self,
        _tool: u32,
        tool_name: &str,
        _encoded_args: Vec<Vec<u8>>,
        cancel: Arc<AtomicBool>,
        on_reply: Box<dyn FnOnce(ActorCallReply) + Send + 'static>,
    ) {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        if let Err(mpsc::SendError(FakeActorMsg::Call { reply, .. })) =
            self.tx.send(FakeActorMsg::Call {
                tool_name: tool_name.to_string(),
                cancel,
                reply: ActorReplySink::Callback(on_reply),
            })
        {
            reply.send(ActorCallReply::Down);
        }
    }
}

fn run_slow_actor_scenario(engine: Engine, scheduler_workers: usize) -> TestResult<()> {
    let dir = TempDir::new("sim-offload")?;
    let src = r##"module Main
use Process

durable actor Vault
  state Int = 0
  calls slow, hang, mutate
end

fn slow(s: Int, _t: Time) : Text
  "#{s}"
end

fn hang(s: Int, _t: Time) : Text
  "#{s}"
end

fn mutate(s: Int, _t: Time) : (Int, Int)
  (s + 1, s + 1)
end

fn main(procs: Processes, clock: Clock, vault: Vault)
  (done_pid, done_box) = Processes.open_mailbox[Text](procs, 16) or stop "open done"
  (mon_pid, mon_box) = Processes.open_mailbox[Int](procs, 16) or stop "open mon"

  slow_worker = procs.spawn[Int](
    Process.default_options(),
    fn(_inbox)
      _ = vault.slow
      case done_pid.send("slow_done")
        Ok(_): Unit
        Error(_): Unit
      end
    end
  ) or stop "spawn slow"

  clock.sleep(20.milliseconds)

  t0 = clock.monotonic
  fast_worker = procs.spawn[Int](
    Process.default_options(),
    fn(_inbox)
      case done_pid.send("fast_done")
        Ok(_): Unit
        Error(_): Unit
      end
    end
  ) or stop "spawn fast"

  first = case done_box.receive(500.milliseconds)
    Ok(tag): tag
    Error(_): stop "fast worker stalled behind slow actor"
  end
  assert first == "fast_done"
  assert (clock.monotonic - t0) < 120.milliseconds

  second = case done_box.receive(2.seconds)
    Ok(tag): tag
    Error(_): stop "slow worker did not complete"
  end
  assert second == "slow_done"

  hang_worker = procs.spawn[Int](
    Process.default_options(),
    fn(_inbox)
      _ = vault.hang
      Unit
    end
  ) or stop "spawn hang"
  clock.sleep(50.milliseconds)

  timeout_worker = procs.spawn[Int](
    Process.default_options(),
    fn(_inbox)
      _ = vault.mutate
      Unit
    end
  ) or stop "spawn timeout"
  mon_ref = Process.monitor(procs, mon_box, timeout_worker) or stop "monitor timeout"

  timed_out = case mon_box.receive_signal(2.seconds)
    Ok(Process.Down(monitor: m, reason: Process.Stopped(reason: msg))):
      m == mon_ref and msg == "actor call timed out"
    else: false
  end
  assert timed_out

  _ = slow_worker
  _ = fast_worker
  _ = hang_worker
  _ = mon_pid
end
"##;

    let (wire, main_fn) = compile_wire(dir.path(), "prog", src)?;
    let file = load(&wire).map_err(|e| e.reason)?;
    let slow_ty = file.services[0].tools[0].result_type;
    let mutate_reply_ty = file.services[0].tools[2].result_type;
    let mut ok_text_bytes = Vec::new();
    let enc_heap = mo_heap::Heap::new(1024 * 1024);
    let ok_text = enc_heap.alloc_text("0".to_string()).map_err(|_| "oom")?;
    mo_heap::saved::encode_value(&file.types, slow_ty, &ok_text, &mut ok_text_bytes)
        .map_err(|e| e.refusal_message())?;

    let backend = QueuedSlowActor::start(
        Duration::from_millis(160),
        Duration::from_millis(1000),
        ok_text_bytes,
        slow_ty,
        mutate_reply_ty,
    );
    let mut image = Image::init(file, Limits::default()).map_err(|e| e.1.reason)?;
    image.set_engine(engine).map_err(|e| e.to_string())?;
    let mut external_actors: HashMap<u32, Arc<dyn ActorBackend>> = HashMap::new();
    external_actors.insert(0, Arc::clone(&backend) as Arc<dyn ActorBackend>);
    let (_handle, upgrade_rx) = code_upgrade_channel();
    let mut host = HostContext::stdio(Vec::new(), Vec::new());

    let outcome = Process::run_main_upgradable(
        UpgradableMainConfig {
            image,
            main_fn,
            actors_by_name: HashMap::new(),
            external_actors,
            limits: Limits::default(),
            scheduler_workers,
            actor_call_timeout: Some(Duration::from_millis(240)),
        },
        &mut host,
        upgrade_rx,
        None,
    );
    backend.shutdown();

    assert!(backend.slow_started.load(Ordering::Acquire));
    assert_eq!(
        backend.mutations.load(Ordering::Acquire),
        0,
        "timed-out queued actor mutation must be cancelled before dispatch"
    );
    match outcome {
        ControlledOutcome::Returned(_) => Ok(()),
        ControlledOutcome::Failed(d) | ControlledOutcome::Stopped(d) => Err(format!(
            "engine={engine:?} workers={scheduler_workers} failed: {} ({:?})",
            d.reason, d.detail
        )
        .into()),
        ControlledOutcome::Cancelled => Err("unexpected cancellation".into()),
    }
}

#[test]
fn slow_actor_offload_and_timeout_cancellation_vm_and_jit() -> TestResult<()> {
    run_slow_actor_scenario(Engine::Vm, 1)?;
    run_slow_actor_scenario(Engine::Vm, 2)?;
    #[cfg(feature = "jit")]
    {
        run_slow_actor_scenario(Engine::Jit, 1)?;
        run_slow_actor_scenario(Engine::Jit, 2)?;
    }
    Ok(())
}

#[test]
fn aggregate_max_heap_caps_children_and_mailboxes() -> TestResult<()> {
    let dir = TempDir::new("agg-heap")?;

    let child_src = r##"module ChildCap
use Process

fn make_blob(doublings: Int) : Text
  var s = "0123456789abcdef"
  var i = 0
  while i < doublings
    s = "#{s}#{s}"
    i = i + 1
  end
  s
end

fn main(procs: Processes)
  (ready_pid, ready_box) = Processes.open_mailbox[Int](procs, 32) or stop "open ready"
  (_mon_pid, mon_box) = Processes.open_mailbox[Int](procs, 32) or stop "open mon"

  var i = 0
  while i < 8
    w = case procs.spawn[Pid(Int)](
      Process.default_options(),
      fn(inbox)
        case inbox.receive(5.seconds)
          Ok(rp):
            blob = make_blob(17)
            case inbox.receive(5.seconds)
              Ok(_): Unit
              Error(_): Unit
            end
            case rp.send(blob.byte_count)
              Ok(_): Unit
              Error(_): Unit
            end
          Error(_): Unit
        end
      end
    )
      Ok(p): p
      Error(_): stop "spawn child"
    end
    _ = Process.monitor(procs, mon_box, w) or stop "monitor child"
    case w.send(ready_pid)
      Ok(_): Unit
      Error(_): Unit
    end
    i = i + 1
  end

  var ooms = 0
  var waited = 0
  while waited < 8 and ooms == 0
    case mon_box.receive_signal(5.seconds)
      Ok(Process.Down(monitor: _, reason: Process.OutOfMemory)):
        ooms = ooms + 1
        waited = waited + 1
      Ok(Process.Down(monitor: _, reason: _)):
        waited = waited + 1
      else:
        waited = 8
    end
  end
  assert ooms >= 1
  _ = ready_box
end
"##;
    let child_path = dir.path().join("child-cap.mo");
    fs::write(&child_path, child_src)?;

    for sched in ["1", "2"] {
        let out = Command::new(mo_bin())
            .args([
                "run",
                "--max-heap",
                "8MiB",
                "--schedulers",
                sched,
                child_path.to_str().ok_or("bad path")?,
            ])
            .output()?;
        assert!(
            out.status.success(),
            "child cap test (--schedulers {sched}) failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let mailbox_src = r##"module MailboxCap
use Process

fn make_blob(doublings: Int) : Text
  var s = "0123456789abcdef"
  var i = 0
  while i < doublings
    s = "#{s}#{s}"
    i = i + 1
  end
  s
end

fn main(procs: Processes)
  (flood_pid, flood_box) = Processes.open_mailbox[Text](procs, 64) or stop "open flood"
  (_mon_pid, mon_box) = Processes.open_mailbox[Int](procs, 16) or stop "open mon"

  flooder = case procs.spawn[Pid(Text)](
    Process.default_options(),
    fn(inbox)
      case inbox.receive(5.seconds)
        Ok(fp):
          chunk = make_blob(16)
          var i = 0
          while i < 20
            case fp.send_wait(chunk, 1.second)
              Ok(_): Unit
              Error(_): Unit
            end
            i = i + 1
          end
        Error(_): Unit
      end
    end
  )
    Ok(p): p
    Error(_): stop "spawn flooder"
  end
  mon_ref = Process.monitor(procs, mon_box, flooder) or stop "monitor flooder"
  case flooder.send(flood_pid)
    Ok(_): Unit
    Error(_): Unit
  end

  hit_oom = case mon_box.receive_signal(10.seconds)
    Ok(Process.Down(monitor: m, reason: Process.OutOfMemory)): m == mon_ref
    else: false
  end
  assert hit_oom

  flood_box.close
  reclaimed = make_blob(18)
  assert reclaimed.byte_count == 4194304
end
"##;
    let mbox_path = dir.path().join("mailbox-cap.mo");
    fs::write(&mbox_path, mailbox_src)?;

    for sched in ["1", "2"] {
        let out = Command::new(mo_bin())
            .args([
                "run",
                "--max-heap",
                "8MiB",
                "--schedulers",
                sched,
                mbox_path.to_str().ok_or("bad path")?,
            ])
            .output()?;
        assert!(
            out.status.success(),
            "mailbox cap test (--schedulers {sched}) failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

#[test]
fn mo_serve_max_heap_and_non_stalling_durable_actor() -> TestResult<()> {
    let dir = TempDir::new("serve-max-heap")?;
    let data_dir = dir.path().join("data");
    fs::create_dir_all(&data_dir)?;
    let ready_file = dir.path().join("ready.txt");
    let src_path = dir.path().join("serve-cap-app.mo");

    let src = r##"module ServeCapApp
use HttpServer
use Web

durable actor SlowVault
  state Int = 0
  calls slow_work, get
end

fn spin(n: Int) : Int
  var i = 0
  var acc = 0
  while i < n
    acc = (acc + i) % 1000000
    i = i + 1
  end
  acc
end

fn slow_work(s: Int, _t: Time) : (Int, Int)
  _ = spin(40000)
  (s + 1, s + 1)
end

fn get(s: Int, _t: Time) : Text
  "#{s}"
end

struct Ctx
  vault: SlowVault
end

fn main(http: HttpServer, procs: Processes, env: Env, vault: SlowVault)
  port = case env.get("MO_PORT")
    Some(s): s.to_int or 0
    None: 0
  end
  router = Web.new[Ctx]().get("/ping", fn(_c, _w)
    HttpServer.text(200, "pong")
  end).get("/slow", fn(c, _w)
    n = c.vault.slow_work
    HttpServer.text(200, "slow=#{n}")
  end).get("/oom", fn(_c, _w)
    var s = "0123456789abcdef"
    var i = 0
    while i < 20
      s = "#{s}#{s}"
      i = i + 1
    end
    HttpServer.text(200, "len=#{s.byte_count}")
  end)
  ctx = Ctx(vault: vault)
  listener = HttpServer.listen(http, HttpServer.config("127.0.0.1", port)) or stop "listen"
  case Web.serve(router, ctx, listener, procs)
    Ok(_): Unit
    Error(e): stop "#{e}"
  end
end
"##;
    fs::write(&src_path, src)?;

    let mut child = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                src_path.to_str().ok_or("bad src")?,
                "--data",
                data_dir.to_str().ok_or("bad data")?,
                "--port",
                "0",
                "--bind",
                "127.0.0.1",
                "--schedulers",
                "1",
                "--max-heap",
                "12MiB",
                "--ready-file",
                ready_file.to_str().ok_or("bad ready")?,
                "--unconfined",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    );

    let port = wait_for_ready_port(&ready_file, &mut child)?;
    let (code, body) = http_get(port, "/ping", Duration::from_secs(5))?;
    assert_eq!(code, 200);
    assert_eq!(body, "pong");

    let slow_handle = thread::spawn(move || {
        http_get(port, "/slow", Duration::from_secs(10)).map_err(|e| e.to_string())
    });
    thread::sleep(Duration::from_millis(30));
    let ping_start = Instant::now();
    let (ping_code, ping_body) = http_get(port, "/ping", Duration::from_secs(5))?;
    let ping_elapsed = ping_start.elapsed();
    assert_eq!(ping_code, 200);
    assert_eq!(ping_body, "pong");
    assert!(
        ping_elapsed < Duration::from_millis(200),
        "ping stalled for {ping_elapsed:?} behind slow durable actor"
    );
    let (slow_code, slow_body) = slow_handle.join().map_err(|_| "slow thread panicked")??;
    assert_eq!(slow_code, 200);
    assert_eq!(slow_body, "slow=1");

    let oom_res = http_get(port, "/oom", Duration::from_secs(5));
    assert!(
        oom_res.is_err() || matches!(oom_res, Ok((status, _)) if status != 200),
        "expected /oom handler to trip --max-heap 12MiB instead of returning 200 OK"
    );

    let (after_code, after_body) = http_get(port, "/ping", Duration::from_secs(5))?;
    assert_eq!(after_code, 200);
    assert_eq!(after_body, "pong");

    let status = child.terminate_and_wait()?;
    assert!(
        status.success() || status.code().is_none(),
        "mo serve exited with unexpected status {status}"
    );
    Ok(())
}
