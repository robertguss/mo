#![forbid(unsafe_code)]
#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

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
            std::thread::sleep(Duration::from_millis(20));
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

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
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
            let mut err_text = String::new();
            if let Some(mut stderr) = c.stderr.take() {
                let _ = stderr.read_to_string(&mut err_text);
            }
            return Err(format!("mo serve exited early with {status}: {err_text}").into());
        }
        std::thread::sleep(Duration::from_millis(25));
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

fn http_post_mcp(port: u16, token: Option<&str>, body: &str) -> std::io::Result<(u16, String)> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let auth = match token {
        Some(t) => format!("Authorization: Bearer {t}\r\n"),
        None => String::new(),
    };
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nAccept: application/json\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, resp_body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| std::io::Error::other(format!("malformed HTTP response: {text}")))?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| std::io::Error::other(format!("malformed status line: {head}")))?;
    Ok((status, resp_body.to_string()))
}

fn mcp_init_body() -> &'static str {
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#
}

fn wait_for_mcp_version(port: u16, token: &str, version: &str) -> TestResult<String> {
    let deadline = Instant::now() + TIMEOUT;
    let needle = format!("\"version\":\"{version}\"");
    let mut last = String::new();
    while Instant::now() < deadline {
        if let Ok((status, body)) = http_post_mcp(port, Some(token), mcp_init_body()) {
            if status == 200 && body.contains(&needle) {
                return Ok(body);
            }
            last = format!("status={status} body={body}");
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    Err(format!("timed out waiting for MCP server version {version}; last: {last}").into())
}

fn wait_for_file_contains(path: &Path, needle: &str, child: &mut ChildGuard) -> TestResult<String> {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(path)
            && content.contains(needle)
        {
            return Ok(content);
        }
        if let Some(c) = child.0.as_mut()
            && let Some(status) = c.try_wait()?
        {
            return Err(format!("child exited early with {status}").into());
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let current = fs::read_to_string(path).unwrap_or_default();
    Err(format!("timed out waiting for {needle:?} in {current:?}").into())
}

#[test]
fn task_queue_hybrid_serve_and_live_mo_push_preserves_sqlite_state() -> TestResult<()> {
    let dir = TempDir::new("hybrid-tq")?;
    let v1_dir = dir.path().join("v1");
    let v2_dir = dir.path().join("v2");
    let data_dir = dir.path().join("data");
    fs::create_dir_all(&v1_dir)?;
    fs::create_dir_all(&v2_dir)?;
    fs::create_dir_all(&data_dir)?;

    let src_dir = repo_root().join("services/task-queue");
    let main_v1 = fs::read_to_string(src_dir.join("main.mo"))?;
    let job_queue = fs::read_to_string(src_dir.join("job-queue.mo"))?;
    assert!(
        main_v1.contains("\"task-queue\", \"0.1.0\""),
        "expected task-queue 0.1.0 version marker"
    );
    let main_v2 = main_v1.replacen("\"task-queue\", \"0.1.0\"", "\"task-queue\", \"0.2.0\"", 1);

    fs::write(v1_dir.join("main.mo"), &main_v1)?;
    fs::write(v1_dir.join("job-queue.mo"), &job_queue)?;
    fs::write(v2_dir.join("main.mo"), &main_v2)?;
    fs::write(v2_dir.join("job-queue.mo"), &job_queue)?;

    let admin_socket = dir.path().join("admin.sock");
    let ready_file = dir.path().join("ready.json");
    let token = "test-queue-secret-token";

    let mut serve = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                v1_dir.join("main.mo").to_str().ok_or("bad v1 path")?,
                "--data",
                data_dir.to_str().ok_or("bad data path")?,
                "--port",
                "0",
                "--admin-socket",
                admin_socket.to_str().ok_or("bad socket path")?,
                "--ready-file",
                ready_file.to_str().ok_or("bad ready path")?,
                "--unconfined",
            ])
            .env("QUEUE_TOKEN", token)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );

    let port = wait_for_ready_port(&ready_file, &mut serve)?;

    let (unauth_status, _) = http_post_mcp(port, None, mcp_init_body())?;
    assert_eq!(unauth_status, 401);

    let init_v1 = wait_for_mcp_version(port, token, "0.1.0")?;
    assert!(
        init_v1.contains("task-queue"),
        "unexpected init v1: {init_v1}"
    );

    let submit_req = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"submit","arguments":{"payload":"job-before-push"}}}"#;
    let (submit_status, submit_body) = http_post_mcp(port, Some(token), submit_req)?;
    assert_eq!(submit_status, 200, "submit failed: {submit_body}");
    assert!(
        !submit_body.contains("\"isError\":true"),
        "submit error: {submit_body}"
    );

    let stats_req = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"stats","arguments":{}}}"#;
    let (stats_status, stats_body) = http_post_mcp(port, Some(token), stats_req)?;
    assert_eq!(stats_status, 200, "stats failed: {stats_body}");
    assert!(
        stats_body.contains("\\\"total\\\":1") || stats_body.contains("\"total\":1"),
        "unexpected stats: {stats_body}"
    );

    let push_out = Command::new(mo_bin())
        .args([
            "push",
            v2_dir.join("main.mo").to_str().ok_or("bad v2 path")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("bad socket path")?,
        ])
        .output()?;
    assert!(
        push_out.status.success(),
        "mo push failed: stdout={} stderr={}",
        String::from_utf8_lossy(&push_out.stdout),
        String::from_utf8_lossy(&push_out.stderr)
    );

    let init_v2 = wait_for_mcp_version(port, token, "0.2.0")?;
    assert!(
        init_v2.contains("0.2.0"),
        "expected upgraded version on same port: {init_v2}"
    );

    let (stats2_status, stats2_body) = http_post_mcp(port, Some(token), stats_req)?;
    assert_eq!(stats2_status, 200, "post-push stats failed: {stats2_body}");
    assert!(
        stats2_body.contains("\\\"total\\\":1") || stats2_body.contains("\"total\":1"),
        "expected preserved SQLite job after mo push: {stats2_body}"
    );

    let lease_req = r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"lease","arguments":{}}}"#;
    let (lease_status, lease_body) = http_post_mcp(port, Some(token), lease_req)?;
    assert_eq!(lease_status, 200, "lease failed: {lease_body}");
    assert!(
        lease_body.contains("job-before-push"),
        "expected leased payload from pre-push state: {lease_body}"
    );

    let exit = serve.terminate_and_wait()?;
    assert!(
        exit.success(),
        "mo serve should exit 0 on SIGTERM, got {exit}"
    );
    Ok(())
}

#[test]
fn mo_run_watch_restarts_on_file_edit() -> TestResult<()> {
    let dir = TempDir::new("watch-run")?;
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&work_dir)?;

    let main_mo = dir.path().join("main.mo");
    let marker = work_dir.join("runs.txt");

    let program_v1 = r##"module Main

fn main(files: Files, clock: Clock)
  prev = case files.read_text("runs.txt")
    Ok(t): t
    Error(_): ""
  end
  case files.write_text("runs.txt", "#{prev}v1\n")
    Ok(_): Unit
    Error(e): stop "#{e}"
  end
  clock.sleep(10.seconds)
end
"##;
    let program_v2 = r##"module Main

fn main(files: Files, clock: Clock)
  prev = case files.read_text("runs.txt")
    Ok(t): t
    Error(_): ""
  end
  case files.write_text("runs.txt", "#{prev}v2\n")
    Ok(_): Unit
    Error(e): stop "#{e}"
  end
  clock.sleep(10.seconds)
end
"##;
    fs::write(&main_mo, program_v1)?;

    let mut watcher = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "run",
                "--watch",
                "--root",
                work_dir.to_str().ok_or("bad work dir")?,
                main_mo.to_str().ok_or("bad main path")?,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );

    wait_for_file_contains(&marker, "v1\n", &mut watcher)?;

    std::thread::sleep(Duration::from_millis(120));
    fs::write(&main_mo, program_v2)?;

    let content = wait_for_file_contains(&marker, "v2\n", &mut watcher)?;
    assert!(content.contains("v1\n"), "missing v1 marker: {content}");
    assert!(content.contains("v2\n"), "missing v2 marker: {content}");

    let exit = watcher.terminate_and_wait()?;
    assert!(
        exit.success(),
        "mo run --watch should exit 0 on SIGTERM, got {exit}"
    );
    Ok(())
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
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| std::io::Error::other(format!("malformed status: {head}")))?;
    Ok((status, body.to_string()))
}

fn wait_for_http_body(port: u16, path: &str, expected: &str) -> TestResult<String> {
    let deadline = Instant::now() + TIMEOUT;
    let mut last = String::new();
    while Instant::now() < deadline {
        if let Ok((st, body)) = http_get_text(port, path) {
            if st == 200 && body == expected {
                return Ok(body);
            }
            last = format!("status={st} body={body}");
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    Err(format!("timed out waiting for {expected:?} on {path}; last={last}").into())
}

#[test]
fn multi_actor_web_start_push_adds_actor_migrates_restarts_folder_only_and_build_refuses_durable()
-> TestResult<()> {
    let dir = TempDir::new("hybrid-multi")?;
    let v1_dir = dir.path().join("v1");
    let v2_dir = dir.path().join("v2");
    let data_dir = dir.path().join("data");
    fs::create_dir_all(&v1_dir)?;
    fs::create_dir_all(&v2_dir)?;
    fs::create_dir_all(&data_dir)?;

    let alpha_mo = r##"module AlphaMod
expose Alpha

durable actor Alpha
  state Int = 0
  calls bump_a, get_a
end

fn bump_a(s: Int, _t: Time) : (Int, Int)
  (s + 1, s + 1)
end

fn get_a(s: Int, _t: Time) : Text
  "#{s}"
end
"##;
    let beta_v1 = r#"module BetaMod
expose Beta, BetaState(..)

struct BetaState
  n: Int
end

durable actor Beta
  state BetaState = BetaState(n: 10)
  calls bump_b, get_b
end

fn bump_b(s: BetaState, _t: Time) : (BetaState, Int)
  next = s.n + 5
  (BetaState(n: next), next)
end

fn get_b(s: BetaState, _t: Time) : Int
  s.n
end
"#;
    let beta_v2 = r##"module BetaMod
expose Beta, BetaNew(..), migrate_beta
use UpgradeOld

struct BetaNew
  n: Int
  tag: Text
end

durable actor Beta
  state BetaNew = BetaNew(n: 10, tag: "fresh")
  calls bump_b, get_b
end

fn migrate_beta(old: UpgradeOld.BetaState) : BetaNew
  BetaNew(n: old.n + 100, tag: "migrated")
end

fn bump_b(s: BetaNew, _t: Time) : (BetaNew, Int)
  next = s.n + 5
  (BetaNew(n: next, tag: s.tag), next)
end

fn get_b(s: BetaNew, _t: Time) : Text
  "#{s.tag}:#{s.n}"
end
"##;
    let gamma_v2 = r##"module GammaMod
expose Gamma

durable actor Gamma
  state Int = 77
  calls bump_g, get_g
end

fn bump_g(s: Int, _t: Time) : (Int, Int)
  (s + 1, s + 1)
end

fn get_g(s: Int, _t: Time) : Text
  "#{s}"
end
"##;
    let main_v1 = r##"module Main
use HttpServer
use Web
use AlphaMod
use BetaMod

struct Ctx
  alpha: AlphaMod.Alpha
  beta: BetaMod.Beta
  sql: Sqlite
end

fn main(http: HttpServer, procs: Processes, env: Env, sql: Sqlite, alpha: AlphaMod.Alpha, beta: BetaMod.Beta)
  port = case env.get("MO_PORT")
    Some(s): s.to_int or 0
    None: 0
  end
  router = Web.new[Ctx]().get("/ver", fn(_c, _w)
    HttpServer.text(200, "v1")
  end).get("/bump", fn(c, _w)
    a = c.alpha.bump_a
    b = c.beta.bump_b
    HttpServer.text(200, "#{a}:#{b}")
  end).get("/protect", fn(c, _w)
    s1 = case c.sql.open("service.sqlite")
      Error(_): "blocked1"
      Ok(_): "allowed1"
    end
    s2 = case c.sql.open("actors/Alpha.sqlite")
      Error(_): "blocked2"
      Ok(_): "allowed2"
    end
    HttpServer.text(200, "#{s1},#{s2}")
  end)
  ctx = Ctx(alpha: alpha, beta: beta, sql: sql)
  (_bound_port, _srv) = Web.start(router, ctx, http, procs, HttpServer.config("127.0.0.1", port)) or stop "start"
  (_pid, hold) = Processes.open_mailbox[Unit](procs, 1) or stop "mb"
  while true
    case hold.receive(60.seconds)
      Ok(_): return Unit
      Error(_): Unit
    end
  end
end
"##;
    let main_v2 = r##"module Main
use HttpServer
use Web
use AlphaMod
use BetaMod
use GammaMod

struct Ctx
  alpha: AlphaMod.Alpha
  beta: BetaMod.Beta
  gamma: GammaMod.Gamma
end

fn main(http: HttpServer, procs: Processes, env: Env, alpha: AlphaMod.Alpha, beta: BetaMod.Beta, gamma: GammaMod.Gamma)
  port = case env.get("MO_PORT")
    Some(s): s.to_int or 0
    None: 0
  end
  router = Web.new[Ctx]().get("/ver", fn(_c, _w)
    HttpServer.text(200, "v2")
  end).get("/state", fn(c, _w)
    a = c.alpha.get_a
    b = c.beta.get_b
    g = c.gamma.get_g
    HttpServer.text(200, "a=#{a}|b=#{b}|g=#{g}")
  end).get("/bump-g", fn(c, _w)
    g = c.gamma.bump_g
    HttpServer.text(200, "g=#{g}")
  end)
  ctx = Ctx(alpha: alpha, beta: beta, gamma: gamma)
  (_bound_port, _srv) = Web.start(router, ctx, http, procs, HttpServer.config("127.0.0.1", port)) or stop "start"
  (_pid, hold) = Processes.open_mailbox[Unit](procs, 1) or stop "mb"
  while true
    case hold.receive(60.seconds)
      Ok(_): return Unit
      Error(_): Unit
    end
  end
end
"##;

    fs::write(v1_dir.join("alpha-mod.mo"), alpha_mo)?;
    fs::write(v1_dir.join("beta-mod.mo"), beta_v1)?;
    fs::write(v1_dir.join("main.mo"), main_v1)?;

    fs::write(v2_dir.join("alpha-mod.mo"), alpha_mo)?;
    fs::write(v2_dir.join("beta-mod.mo"), beta_v2)?;
    fs::write(v2_dir.join("gamma-mod.mo"), gamma_v2)?;
    fs::write(v2_dir.join("main.mo"), main_v2)?;

    let built_bin = dir.path().join("built-hybrid");
    let build_res = Command::new(mo_bin())
        .args([
            "build",
            v1_dir.join("main.mo").to_str().ok_or("path")?,
            "-o",
            built_bin.to_str().ok_or("path")?,
        ])
        .output()?;
    assert_eq!(build_res.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&build_res.stderr).contains("E1408"),
        "expected E1408 from mo build on durable actor, got: {}",
        String::from_utf8_lossy(&build_res.stderr)
    );

    let admin_socket = dir.path().join("admin.sock");
    let ready_file = dir.path().join("ready.json");

    let mut serve = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                v1_dir.join("main.mo").to_str().ok_or("path")?,
                "--data",
                data_dir.to_str().ok_or("path")?,
                "--port",
                "0",
                "--admin-socket",
                admin_socket.to_str().ok_or("path")?,
                "--ready-file",
                ready_file.to_str().ok_or("path")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );

    let port = wait_for_ready_port(&ready_file, &mut serve)?;
    wait_for_http_body(port, "/ver", "v1")?;

    let (pst, pbody) = http_get_text(port, "/protect")?;
    assert_eq!(pst, 200);
    assert_eq!(pbody, "blocked1,blocked2");

    let (bst, bbody) = http_get_text(port, "/bump")?;
    assert_eq!(bst, 200);
    assert_eq!(bbody, "1:15");
    assert!(!data_dir.join("service.sqlite").exists());

    let push_out = Command::new(mo_bin())
        .args([
            "push",
            v2_dir.join("main.mo").to_str().ok_or("path")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("path")?,
            "--migrate",
            "BetaMod.migrate_beta",
        ])
        .output()?;
    assert!(
        push_out.status.success(),
        "multi-actor mo push failed: stdout={} stderr={}",
        String::from_utf8_lossy(&push_out.stdout),
        String::from_utf8_lossy(&push_out.stderr)
    );

    wait_for_http_body(port, "/ver", "v2")?;
    let (_, sbody) = http_get_text(port, "/state")?;
    assert_eq!(sbody, "a=1|b=migrated:115|g=77");

    let (_, gbody) = http_get_text(port, "/bump-g")?;
    assert_eq!(gbody, "g=78");

    let exit1 = serve.terminate_and_wait()?;
    assert!(exit1.success(), "expected clean stop, got {exit1}");

    let ready_file_2 = dir.path().join("ready2.json");
    let mut serve_folder = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                "--data",
                data_dir.to_str().ok_or("path")?,
                "--ready-file",
                ready_file_2.to_str().ok_or("path")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let port2 = wait_for_ready_port(&ready_file_2, &mut serve_folder)?;
    wait_for_http_body(port2, "/state", "a=1|b=migrated:115|g=78")?;
    assert!(!data_dir.join("service.sqlite").exists());

    let exit2 = serve_folder.terminate_and_wait()?;
    assert!(
        exit2.success(),
        "expected clean folder-only stop, got {exit2}"
    );

    let watch_arg_mo = dir.path().join("watch-arg.mo");
    let watch_arg_out = dir.path().join("watch-arg.txt");
    fs::write(
        &watch_arg_mo,
        r##"module WatchArg

fn main(args: Args, files: Files, clock: Clock)
  joined = args.list.join(",")
  case files.write_text("watch-arg.txt", joined)
    Ok(_): Unit
    Error(e): stop "#{e}"
  end
  clock.sleep(10.seconds)
end
"##,
    )?;
    let mut watch_child = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "run",
                "--watch",
                "--root",
                dir.path().to_str().ok_or("path")?,
                watch_arg_mo.to_str().ok_or("path")?,
                "--watch",
                "extra",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let recorded_args = wait_for_file_contains(&watch_arg_out, "--watch,extra", &mut watch_child)?;
    assert_eq!(recorded_args, "--watch,extra");
    let _ = watch_child.terminate_and_wait()?;

    Ok(())
}

#[test]
fn mo_serve_unifies_data_root_protects_actor_stores_and_creates_0600_sqlite() -> TestResult<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new("hybrid-root")?;
    let src_dir = dir.path().join("src");
    let data_dir = dir.path().join("data");
    let other_cwd = dir.path().join("other-cwd");
    fs::create_dir_all(&src_dir)?;
    fs::create_dir_all(&data_dir)?;
    fs::create_dir_all(&other_cwd)?;

    fs::write(src_dir.join("src-only.txt"), "source-tree")?;
    fs::write(data_dir.join("data-only.txt"), "data-tree")?;
    fs::create_dir_all(data_dir.join("work"))?;
    std::os::unix::fs::symlink("service.sqlite", data_dir.join("link_store"))?;
    std::os::unix::fs::symlink("actors", data_dir.join("link_actors"))?;
    std::os::unix::fs::symlink(".", data_dir.join("link_root"))?;

    let main_mo = src_dir.join("main.mo");
    fs::write(
        &main_mo,
        r##"module Main
use Command
use HttpServer
use Process
use Web

durable actor Ping
  state Int = 1
  calls val
end

fn val(s: Int, _t: Time) : Text
  "#{s}"
end

struct Ctx
  ping: Ping
  files: Files
  rfiles: ReadFiles
  sql: Sqlite
  cmd: Command
  procs: Processes
end

fn check_route(c: Ctx, _w: Web.Context) : HttpServer.Response
  db = case c.sql.open("app.sqlite")
    Ok(d): d
    Error(e): return HttpServer.text(500, "open-err:#{e}")
  end
  case db.run("CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY)", [])
    Ok(_): Unit
    Error(e): return HttpServer.text(500, "ddl-err:#{e}")
  end
  case db.run("INSERT OR REPLACE INTO kv (k) VALUES ('ok')", [])
    Ok(_): Unit
    Error(e): return HttpServer.text(500, "ins-err:#{e}")
  end
  f_sees_db = c.files.exists?("app.sqlite")
  rf_sees_db = c.rfiles.exists?("app.sqlite")
  f_sees_data = c.files.exists?("data-only.txt")
  f_sees_src = c.files.exists?("src-only.txt")
  f_sees_store = c.files.exists?("service.sqlite") or c.files.exists?("Service.sqlite") or c.files.exists?("actors") or c.files.exists?("link_store") or c.files.exists?("link_actors")
  rf_blocked = case c.rfiles.read_bytes("service.sqlite")
    Error(_): true
    Ok(_): false
  end
  symlink_write_blocked = case c.files.write_text("link_actors/evil.txt", "owned")
    Error(_): true
    Ok(_): false
  end
  sql_store_blocked = case c.sql.open("Service.sqlite")
    Error(_):
      case c.sql.open("link_actors/evil.sqlite")
        Error(_): true
        Ok(_): false
      end
    Ok(_): false
  end
  f_list = case c.files.list("link_root")
    Ok(names): names.join(",")
    Error(_): "ERR"
  end
  worker_blocked = case Processes.open_mailbox[Bool](c.procs, 1)
    Error(_): false
    Ok((reply, inbox)):
      files_cap = c.files
      spawned = case Process.spawn[Unit](
        c.procs,
        fn(_in)
          blocked = case files_cap.read_bytes("service.sqlite")
            Error(_): true
            Ok(_): false
          end
          _ = case reply.send(blocked)
            Ok(_): Unit
            Error(_): Unit
          end
        end
      )
        Ok(_): true
        Error(_): false
      end
      val = if spawned
        case inbox.receive(5.seconds)
          Ok(v): v
          Error(_): false
        end
      else
        false
      end
      inbox.close
      val
  end
  cmd_root_blocked = case c.cmd.allow_programs(["pwd"]).run("pwd", [], 5.seconds)
    Error(Command.OutsideFolder(path: _)): true
    Error(_): false
    Ok(_): false
  end
  cmd_actors_blocked = case c.cmd.within("link_actors").allow_programs(["pwd"]).run("pwd", [], 5.seconds)
    Error(Command.OutsideFolder(path: _)): true
    Error(_): false
    Ok(_): false
  end
  cmd_read_root_blocked = case c.cmd.allow_read_path(c.rfiles, ".")
    Error(_):
      case c.cmd.allow_read_path(c.rfiles, "link_store")
        Error(_): true
        Ok(_): false
      end
    Ok(_): false
  end
  pwd_out = case c.cmd.within("work").allow_programs(["pwd"]).run("pwd", [], 5.seconds)
    Ok(o): o.stdout.trim
    Error(e): "CMD_ERR:#{e}"
  end
  HttpServer.text(
    200,
    "#{f_sees_db}|#{rf_sees_db}|#{f_sees_data}|#{f_sees_src}|#{f_sees_store}|#{rf_blocked}|#{worker_blocked}|#{f_list}|#{pwd_out}|#{symlink_write_blocked}|#{sql_store_blocked}|#{cmd_root_blocked}|#{cmd_actors_blocked}|#{cmd_read_root_blocked}"
  )
end

fn main(
  http: HttpServer,
  procs: Processes,
  env: Env,
  files: Files,
  rfiles: ReadFiles,
  sql: Sqlite,
  cmd: Command,
  ping: Ping
)
  port = (env.get("MO_PORT") or "0").to_int or 0
  router = Web.new[Ctx]().get("/check", check_route)
  listener = HttpServer.listen(http, HttpServer.config("127.0.0.1", port)) or stop "listen"
  case Web.serve(
    router,
    Ctx(ping: ping, files: files, rfiles: rfiles, sql: sql, cmd: cmd, procs: procs),
    listener,
    procs
  )
    Ok(_): Unit
    Error(_): Unit
  end
end
"##,
    )?;

    let ready1 = dir.path().join("ready1.json");
    let mut serve1 = ChildGuard::new(
        Command::new(mo_bin())
            .current_dir(&other_cwd)
            .args([
                "serve",
                main_mo.to_str().ok_or("main path")?,
                "--data",
                data_dir.to_str().ok_or("data path")?,
                "--port",
                "0",
                "--bind",
                "127.0.0.1",
                "--schedulers",
                "2",
                "--ready-file",
                ready1.to_str().ok_or("ready1")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let port1 = wait_for_ready_port(&ready1, &mut serve1)?;
    let (st1, body1) = http_get_text(port1, "/check")?;
    assert_eq!(st1, 200, "serve1 /check failed: {body1}");
    let canon_work = fs::canonicalize(data_dir.join("work"))?;
    let parts1: Vec<&str> = body1.split('|').collect();
    assert_eq!(parts1.len(), 14, "unexpected response: {body1}");
    assert_eq!(parts1[0], "true", "Files must see app.sqlite: {body1}");
    assert_eq!(parts1[1], "true", "ReadFiles must see app.sqlite: {body1}");
    assert_eq!(parts1[2], "true", "Files must see data-only.txt: {body1}");
    assert_eq!(
        parts1[3], "false",
        "Files must NOT see src-only.txt: {body1}"
    );
    assert_eq!(
        parts1[4], "false",
        "Files must NOT see reserved store paths: {body1}"
    );
    assert_eq!(
        parts1[5], "true",
        "ReadFiles must reject service.sqlite: {body1}"
    );
    assert_eq!(
        parts1[6], "true",
        "spawned worker must reject service.sqlite: {body1}"
    );
    assert!(
        !parts1[7]
            .split(',')
            .any(|name| name == "service.sqlite" || name == "actors"),
        "list(link_root) must omit reserved stores: {body1}"
    );
    let cmd_pwd1 = fs::canonicalize(parts1[8])?;
    assert_eq!(
        cmd_pwd1, canon_work,
        "Command.within(work) pwd must equal --data DIR/work"
    );
    assert_eq!(
        parts1[9], "true",
        "symlink write to actors/ must be blocked: {body1}"
    );
    assert_eq!(
        parts1[10], "true",
        "Sqlite open of case/symlink store must be blocked: {body1}"
    );
    assert_eq!(
        parts1[11], "true",
        "unnarrowed Command at --data DIR root must fail closed: {body1}"
    );
    assert_eq!(
        parts1[12], "true",
        "Command.within(link_actors) must fail closed: {body1}"
    );
    assert_eq!(
        parts1[13], "true",
        "Command.allow_read_path(., link_store) must fail closed: {body1}"
    );
    assert!(!data_dir.join("actors/evil.txt").exists());
    assert!(!data_dir.join("actors/evil.sqlite").exists());

    let db_mode = fs::metadata(data_dir.join("app.sqlite"))?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(db_mode, 0o600, "app.sqlite must be created 0600");
    for suffix in ["-wal", "-shm"] {
        let sidecar = data_dir.join(format!("app.sqlite{suffix}"));
        if sidecar.exists() {
            let m = fs::metadata(&sidecar)?.permissions().mode() & 0o777;
            assert_eq!(m, 0o600, "app.sqlite{suffix} must be 0600");
        }
    }

    let exit1 = serve1.terminate_and_wait()?;
    assert!(exit1.success(), "serve1 failed to stop cleanly: {exit1}");

    let ready2 = dir.path().join("ready2.json");
    let mut serve2 = ChildGuard::new(
        Command::new(mo_bin())
            .current_dir(&other_cwd)
            .args([
                "serve",
                "--data",
                data_dir.to_str().ok_or("data path")?,
                "--port",
                "0",
                "--bind",
                "127.0.0.1",
                "--ready-file",
                ready2.to_str().ok_or("ready2")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let port2 = wait_for_ready_port(&ready2, &mut serve2)?;
    let (st2, body2) = http_get_text(port2, "/check")?;
    assert_eq!(st2, 200, "folder-only serve2 /check failed: {body2}");
    let parts2: Vec<&str> = body2.split('|').collect();
    assert_eq!(parts2[0], "true");
    assert_eq!(parts2[2], "true");
    assert_eq!(parts2[3], "false");
    assert_eq!(fs::canonicalize(parts2[8])?, canon_work);
    assert_eq!(parts2[11], "true");

    let exit2 = serve2.terminate_and_wait()?;
    assert!(exit2.success(), "serve2 failed to stop cleanly: {exit2}");
    Ok(())
}

#[test]
fn folder_only_startup_refuses_divergent_actor_generations_and_upgrade_converges() -> TestResult<()>
{
    let dir = TempDir::new("hybrid-divergent")?;
    let v1_dir = dir.path().join("v1");
    let v2_dir = dir.path().join("v2");
    let data_v1 = dir.path().join("data-v1");
    let data_v2 = dir.path().join("data-v2");
    let divergent = dir.path().join("divergent");
    fs::create_dir_all(&v1_dir)?;
    fs::create_dir_all(&v2_dir)?;
    fs::create_dir_all(&data_v1)?;
    fs::create_dir_all(&data_v2)?;
    fs::create_dir_all(divergent.join("actors"))?;

    let alpha_src = r##"module AlphaMod
expose Alpha

durable actor Alpha
  state Int = 1
  calls val_a
end

fn val_a(s: Int, _t: Time) : Text
  "#{s}"
end
"##;
    let beta_src = r##"module BetaMod
expose Beta

durable actor Beta
  state Int = 10
  calls val_b
end

fn val_b(s: Int, _t: Time) : Text
  "#{s}"
end
"##;
    let main_program = |tag: &str| {
        format!(
            r##"module Main
use AlphaMod
use BetaMod
use HttpServer
use Web

struct Ctx
  alpha: AlphaMod.Alpha
  beta: BetaMod.Beta
end

fn ver_route(c: Ctx, _w: Web.Context) : HttpServer.Response
  HttpServer.text(200, "{tag}:#{{c.alpha.val_a}}:#{{c.beta.val_b}}")
end

fn main(http: HttpServer, procs: Processes, env: Env, alpha: AlphaMod.Alpha, beta: BetaMod.Beta)
  port = (env.get("MO_PORT") or "0").to_int or 0
  router = Web.new[Ctx]().get("/ver", ver_route)
  listener = HttpServer.listen(http, HttpServer.config("127.0.0.1", port)) or stop "listen"
  case Web.serve(router, Ctx(alpha: alpha, beta: beta), listener, procs)
    Ok(_): Unit
    Error(_): Unit
  end
end
"##
        )
    };

    let main_v1 = v1_dir.join("main.mo");
    let main_v2 = v2_dir.join("main.mo");
    fs::write(v1_dir.join("alpha-mod.mo"), alpha_src)?;
    fs::write(v1_dir.join("beta-mod.mo"), beta_src)?;
    fs::write(&main_v1, main_program("v1"))?;
    fs::write(v2_dir.join("alpha-mod.mo"), alpha_src)?;
    fs::write(v2_dir.join("beta-mod.mo"), beta_src)?;
    fs::write(&main_v2, main_program("v2"))?;

    let ready_v1 = dir.path().join("ready-v1.json");
    let mut serve_v1 = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                main_v1.to_str().ok_or("v1 path")?,
                "--data",
                data_v1.to_str().ok_or("data v1")?,
                "--port",
                "0",
                "--bind",
                "127.0.0.1",
                "--ready-file",
                ready_v1.to_str().ok_or("ready v1")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let port_v1 = wait_for_ready_port(&ready_v1, &mut serve_v1)?;
    assert_eq!(
        http_get_text(port_v1, "/ver")?,
        (200, "v1:1:10".to_string())
    );
    assert!(serve_v1.terminate_and_wait()?.success());

    let ready_v2 = dir.path().join("ready-v2.json");
    let mut serve_v2 = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                main_v2.to_str().ok_or("v2 path")?,
                "--data",
                data_v2.to_str().ok_or("data v2")?,
                "--port",
                "0",
                "--bind",
                "127.0.0.1",
                "--ready-file",
                ready_v2.to_str().ok_or("ready v2")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let port_v2 = wait_for_ready_port(&ready_v2, &mut serve_v2)?;
    assert_eq!(
        http_get_text(port_v2, "/ver")?,
        (200, "v2:1:10".to_string())
    );
    assert!(serve_v2.terminate_and_wait()?.success());

    fs::copy(
        data_v2.join("actors/Alpha.sqlite"),
        divergent.join("actors/Alpha.sqlite"),
    )?;
    fs::copy(
        data_v1.join("actors/Beta.sqlite"),
        divergent.join("actors/Beta.sqlite"),
    )?;

    let refused = Command::new(mo_bin())
        .args([
            "serve",
            "--data",
            divergent.to_str().ok_or("divergent")?,
            "--port",
            "0",
            "--bind",
            "127.0.0.1",
            "--unconfined",
        ])
        .output()?;
    assert_eq!(
        refused.status.code(),
        Some(1),
        "divergent actor stores must fail folder-only startup: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    let refused_err = String::from_utf8_lossy(&refused.stderr);
    assert!(
        refused_err.contains("divergent program generations") && refused_err.contains("--upgrade"),
        "expected actionable --upgrade convergence refusal, got: {refused_err}"
    );

    let ready_conv = dir.path().join("ready-conv.json");
    let mut serve_conv = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                main_v2.to_str().ok_or("v2 path")?,
                "--data",
                divergent.to_str().ok_or("divergent")?,
                "--upgrade",
                "--port",
                "0",
                "--bind",
                "127.0.0.1",
                "--ready-file",
                ready_conv.to_str().ok_or("ready conv")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let port_conv = wait_for_ready_port(&ready_conv, &mut serve_conv)?;
    assert_eq!(
        http_get_text(port_conv, "/ver")?,
        (200, "v2:1:10".to_string())
    );
    assert!(serve_conv.terminate_and_wait()?.success());

    let ready_reopen = dir.path().join("ready-reopen.json");
    let mut serve_reopen = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                "--data",
                divergent.to_str().ok_or("divergent")?,
                "--port",
                "0",
                "--bind",
                "127.0.0.1",
                "--ready-file",
                ready_reopen.to_str().ok_or("ready reopen")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let port_reopen = wait_for_ready_port(&ready_reopen, &mut serve_reopen)?;
    assert_eq!(
        http_get_text(port_reopen, "/ver")?,
        (200, "v2:1:10".to_string())
    );
    assert!(serve_reopen.terminate_and_wait()?.success());
    Ok(())
}

#[test]
fn single_step_live_push_with_separate_migration_module_and_restart() -> Result<(), Box<dyn Error>>
{
    let dir = TempDir::new("separate-mig-live")?;
    let v1_dir = dir.path().join("v1");
    let v2_dir = dir.path().join("v2");
    let v2_mig_dir = v2_dir.join("migrations");
    let data_dir = dir.path().join("data");
    fs::create_dir_all(&v1_dir)?;
    fs::create_dir_all(&v2_mig_dir)?;
    fs::create_dir_all(&data_dir)?;

    let v1_main = v1_dir.join("app.mo");
    fs::write(
        &v1_main,
        r##"module App
expose State(..)
use HttpServer
use Web

struct State
  count: Int
end

durable actor Counter
  state State = State(count: 0)
  calls inc, read
end

fn inc(s: State, _now: Time) : (State, Int)
  next = State(count: s.count + 1)
  (next, next.count)
end

fn read(s: State, _now: Time) : Int
  s.count
end

fn main(http: HttpServer, procs: Processes, env: Env, ctr: Counter)
  port = case env.get("MO_PORT")
    Some(p): p.to_int or 0
    None: 0
  end
  router = Web.new[Counter]().get("/inc", fn(c, _w)
    HttpServer.text(200, "#{c.inc}")
  end).get("/state", fn(c, _w)
    HttpServer.text(200, "v1:#{c.read}")
  end)
  (_bound_port, _srv) = Web.start(router, ctr, http, procs, HttpServer.config("127.0.0.1", port)) or stop "start"
  (_pid, hold) = Processes.open_mailbox[Unit](procs, 1) or stop "mb"
  while true
    case hold.receive(60.seconds)
      Ok(_): return Unit
      Error(_): Unit
    end
  end
end
"##,
    )?;

    let v2_main = v2_dir.join("app.mo");
    fs::write(
        &v2_main,
        r##"module App
expose State(..)
use HttpServer
use Web

struct State
  count: Int
  tag: Text
end

durable actor Counter
  state State = State(count: 0, tag: "fresh")
  calls inc, read, describe
end

fn inc(s: State, _now: Time) : (State, Int)
  next = State(count: s.count + 1, tag: s.tag)
  (next, next.count)
end

fn read(s: State, _now: Time) : Int
  s.count
end

fn describe(s: State, _now: Time) : Text
  "#{s.tag}:#{s.count}"
end

fn main(http: HttpServer, procs: Processes, env: Env, ctr: Counter)
  port = case env.get("MO_PORT")
    Some(p): p.to_int or 0
    None: 0
  end
  router = Web.new[Counter]().get("/inc", fn(c, _w)
    HttpServer.text(200, "#{c.inc}")
  end).get("/state", fn(c, _w)
    HttpServer.text(200, "v2:#{c.describe}")
  end)
  (_bound_port, _srv) = Web.start(router, ctr, http, procs, HttpServer.config("127.0.0.1", port)) or stop "start"
  (_pid, hold) = Processes.open_mailbox[Unit](procs, 1) or stop "mb"
  while true
    case hold.receive(60.seconds)
      Ok(_): return Unit
      Error(_): Unit
    end
  end
end
"##,
    )?;

    fs::write(
        v2_mig_dir.join("v2.mo"),
        r#"module Migrations.V2
use App
use UpgradeOld

fn migrate(old: UpgradeOld.State) : App.State
  App.State(count: old.count * 10, tag: "upgraded")
end
"#,
    )?;

    let admin_socket = dir.path().join("admin.sock");
    let ready_file = dir.path().join("ready1.json");
    let mut serve = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                v1_main.to_str().ok_or("v1 path")?,
                "--data",
                data_dir.to_str().ok_or("data path")?,
                "--port",
                "0",
                "--bind",
                "127.0.0.1",
                "--admin-socket",
                admin_socket.to_str().ok_or("admin path")?,
                "--ready-file",
                ready_file.to_str().ok_or("ready path")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );

    let port = wait_for_ready_port(&ready_file, &mut serve)?;
    wait_for_http_body(port, "/state", "v1:0")?;
    assert_eq!(http_get_text(port, "/inc")?, (200, "1".to_string()));
    assert_eq!(http_get_text(port, "/inc")?, (200, "2".to_string()));
    assert_eq!(http_get_text(port, "/state")?, (200, "v1:2".to_string()));

    let push_out = Command::new(mo_bin())
        .args([
            "push",
            v2_main.to_str().ok_or("v2 path")?,
            "--admin-socket",
            admin_socket.to_str().ok_or("admin path")?,
            "--migrate",
            "Migrations.V2.migrate",
        ])
        .output()?;
    assert!(
        push_out.status.success(),
        "single-step separate migration push failed: stdout={} stderr={}",
        String::from_utf8_lossy(&push_out.stdout),
        String::from_utf8_lossy(&push_out.stderr)
    );

    wait_for_http_body(port, "/state", "v2:upgraded:20")?;
    assert_eq!(http_get_text(port, "/inc")?, (200, "21".to_string()));
    assert!(serve.terminate_and_wait()?.success());

    let ready_file_2 = dir.path().join("ready2.json");
    let mut serve_restart = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                "--data",
                data_dir.to_str().ok_or("data path")?,
                "--ready-file",
                ready_file_2.to_str().ok_or("ready2 path")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let port2 = wait_for_ready_port(&ready_file_2, &mut serve_restart)?;
    wait_for_http_body(port2, "/state", "v2:upgraded:21")?;
    assert!(serve_restart.terminate_and_wait()?.success());
    Ok(())
}
