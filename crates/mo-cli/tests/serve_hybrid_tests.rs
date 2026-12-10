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
  f_sees_store = c.files.exists?("service.sqlite") or c.files.exists?("actors")
  rf_blocked = case c.rfiles.read_bytes("service.sqlite")
    Error(_): true
    Ok(_): false
  end
  f_list = case c.files.list(".")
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
  pwd_out = case c.cmd.allow_programs(["pwd"]).run("pwd", [], 5.seconds)
    Ok(o): o.stdout.trim
    Error(e): "CMD_ERR:#{e}"
  end
  HttpServer.text(
    200,
    "#{f_sees_db}|#{rf_sees_db}|#{f_sees_data}|#{f_sees_src}|#{f_sees_store}|#{rf_blocked}|#{worker_blocked}|#{f_list}|#{pwd_out}"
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
    let canon_data = fs::canonicalize(&data_dir)?;
    let parts1: Vec<&str> = body1.split('|').collect();
    assert_eq!(parts1.len(), 9, "unexpected response: {body1}");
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
        !parts1[7].contains("service.sqlite") && !parts1[7].contains("actors"),
        "list(.) must omit reserved stores: {body1}"
    );
    let cmd_pwd1 = fs::canonicalize(parts1[8])?;
    assert_eq!(cmd_pwd1, canon_data, "Command pwd must equal --data DIR");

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
    assert_eq!(fs::canonicalize(parts2[8])?, canon_data);

    let exit2 = serve2.terminate_and_wait()?;
    assert!(exit2.success(), "serve2 failed to stop cleanly: {exit2}");
    Ok(())
}

#[test]
fn missing_data_dir_reports_mkdir_hint_and_readonly_actor_state_calls_work() -> TestResult<()> {
    let dir = TempDir::new("df012-serve-state")?;
    let src = dir.path().join("main.mo");
    let missing_data = dir.path().join("missing-data");
    let program = r#"module Main

enum ReadErr
  Empty
end

struct State
  count: Int
end

durable actor Counter
  state State = State(count: 0)
  calls increment, snapshot, try_snapshot
end

fn increment(s: State, _t: Time) : (State, Int)
  next = State(count: s.count + 1)
  (next, next.count)
end

fn snapshot(s: State, _t: Time) : State
  s
end

fn try_snapshot(s: State, _t: Time) : Result(State, ReadErr)
  if s.count == 0
    Error(Empty)
  else
    Ok(s)
  end
end

fn main(c: Counter) : Unit
  _ = c
  Unit
end

test "read-only actor calls can return State and Result(State, E)"
  t0 = Time.parse("2026-01-01T00:00:00Z") or stop "time"
  sim = Actor.start_at(Counter, t0)
  assert Actor.send(sim, Counter.try_snapshot) == Ok(Error(Empty))
  assert Actor.send(sim, Counter.increment) == Ok(1)
  assert Actor.send(sim, Counter.snapshot) == Ok(State(count: 1))
  assert Actor.send(sim, Counter.try_snapshot) == Ok(Ok(State(count: 1)))
  assert Actor.send(sim, Counter.snapshot) == Ok(State(count: 1))
end
"#;
    fs::write(&src, program)?;

    let test_out = Command::new(mo_bin())
        .args(["test", src.to_str().ok_or("src")?])
        .output()?;
    assert!(
        test_out.status.success(),
        "mo test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr),
    );

    let serve_out = Command::new(mo_bin())
        .args([
            "serve",
            src.to_str().ok_or("src")?,
            "--data",
            missing_data.to_str().ok_or("missing")?,
            "--port",
            "0",
            "--unconfined",
        ])
        .output()?;
    assert!(!serve_out.status.success(), "expected E1409 refusal");
    let stderr = String::from_utf8_lossy(&serve_out.stderr);
    assert!(
        stderr.contains("error E1409:"),
        "expected E1409 in stderr, got: {stderr}"
    );
    assert!(
        stderr.contains(&format!("mkdir -p {}", missing_data.display())),
        "expected mkdir -p hint in stderr, got: {stderr}"
    );
    assert!(
        !missing_data.exists(),
        "mo serve must not auto-create missing --data folder"
    );
    Ok(())
}

#[test]
fn single_step_migrate_file_works_across_check_diff_rehearse_push_serve_and_restart()
-> TestResult<()> {
    let dir = TempDir::new("df013-migrate-file")?;
    let v1_dir = dir.path().join("v1");
    let v2_dir = dir.path().join("v2");
    let mig_dir = dir.path().join("migrations");
    let live_data = dir.path().join("live-data");
    let offline_data = dir.path().join("offline-data");
    for d in [&v1_dir, &v2_dir, &mig_dir, &live_data, &offline_data] {
        fs::create_dir_all(d)?;
    }

    let v1_main = v1_dir.join("main.mo");
    fs::write(
        &v1_main,
        r##"module Main
use HttpServer
use Web

struct StateV1
  count: Int
end

durable actor Counter
  state StateV1 = StateV1(count: 0)
  calls bump, read
end

fn bump(s: StateV1, _t: Time) : (StateV1, Int)
  next = StateV1(count: s.count + 1)
  (next, next.count)
end

fn read(s: StateV1, _t: Time) : Text
  "v1:#{s.count}"
end

struct Ctx
  counter: Counter
end

fn main(http: HttpServer, procs: Processes, env: Env, counter: Counter)
  port = case env.get("MO_PORT")
    Some(s): s.to_int or 0
    None: 0
  end
  router = Web.new[Ctx]().get("/bump", fn(c, _w)
    n = c.counter.bump
    HttpServer.text(200, "#{n}")
  end).get("/read", fn(c, _w)
    HttpServer.text(200, c.counter.read)
  end)
  ctx = Ctx(counter: counter)
  (_bound_port, _srv) = Web.start(router, ctx, http, procs, HttpServer.config("127.0.0.1", port)) or stop "start"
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

    let v2_main = v2_dir.join("main.mo");
    fs::write(
        &v2_main,
        r##"module Main
expose StateV2(..)
use HttpServer
use Web

struct StateV2
  count: Int
  label: Text
end

durable actor Counter
  state StateV2 = StateV2(count: 0, label: "init")
  calls bump, read
end

fn bump(s: StateV2, _t: Time) : (StateV2, Int)
  next = StateV2(count: s.count + 1, label: s.label)
  (next, next.count)
end

fn read(s: StateV2, _t: Time) : Text
  "#{s.label}:#{s.count}"
end

struct Ctx
  counter: Counter
end

fn main(http: HttpServer, procs: Processes, env: Env, counter: Counter)
  port = case env.get("MO_PORT")
    Some(s): s.to_int or 0
    None: 0
  end
  router = Web.new[Ctx]().get("/bump", fn(c, _w)
    n = c.counter.bump
    HttpServer.text(200, "#{n}")
  end).get("/read", fn(c, _w)
    HttpServer.text(200, c.counter.read)
  end)
  ctx = Ctx(counter: counter)
  (_bound_port, _srv) = Web.start(router, ctx, http, procs, HttpServer.config("127.0.0.1", port)) or stop "start"
  (_pid, hold) = Processes.open_mailbox[Unit](procs, 1) or stop "mb"
  while true
    case hold.receive(60.seconds)
      Ok(_): return Unit
      Error(_): Unit
    end
  end
end

test "v2 stays standalone with zero UpgradeOld imports"
  t0 = Time.parse("2026-01-01T00:00:00Z") or stop "time"
  sim = Actor.start_at(Counter, t0)
  assert Actor.send(sim, Counter.bump) == Ok(1)
  assert Actor.send(sim, Counter.read) == Ok("init:1")
end
"##,
    )?;

    let mig_file = mig_dir.join("v2.mo");
    fs::write(
        &mig_file,
        r##"module MigrateV2
use UpgradeOld
use Main{StateV2}

fn upgrade(old: UpgradeOld.StateV1) : StateV2
  StateV2(count: old.count, label: "migrated")
end
"##,
    )?;

    let v1_s = v1_main.to_str().ok_or("v1")?;
    let v2_s = v2_main.to_str().ok_or("v2")?;
    let mig_s = mig_file.to_str().ok_or("mig")?;

    let check_standalone = Command::new(mo_bin()).args(["check", v2_s]).output()?;
    assert!(
        check_standalone.status.success(),
        "standalone mo check v2 failed: {}",
        String::from_utf8_lossy(&check_standalone.stderr)
    );
    let test_standalone = Command::new(mo_bin()).args(["test", v2_s]).output()?;
    assert!(
        test_standalone.status.success(),
        "standalone mo test v2 failed: {}",
        String::from_utf8_lossy(&test_standalone.stderr)
    );

    let check_up = Command::new(mo_bin())
        .args([
            "check",
            v2_s,
            "--upgrade-from",
            v1_s,
            "--migrate-file",
            mig_s,
            "--migrate",
            "MigrateV2.upgrade",
            "--json",
        ])
        .output()?;
    let check_up_out = String::from_utf8_lossy(&check_up.stdout);
    assert!(
        check_up.status.success(),
        "mo check --upgrade-from --migrate-file failed: stdout={check_up_out} stderr={}",
        String::from_utf8_lossy(&check_up.stderr)
    );
    assert!(
        check_up_out.contains("\"status\":\"accepted\""),
        "unexpected check output: {check_up_out}"
    );

    let diff_out = Command::new(mo_bin())
        .args([
            "diff",
            "--json",
            "--migrate-file",
            mig_s,
            "--migrate",
            "MigrateV2.upgrade",
            v1_s,
            v2_s,
        ])
        .output()?;
    let diff_stdout = String::from_utf8_lossy(&diff_out.stdout);
    assert_eq!(
        diff_out.status.code(),
        Some(0),
        "mo diff --migrate-file failed: stdout={diff_stdout} stderr={}",
        String::from_utf8_lossy(&diff_out.stderr)
    );
    assert!(diff_stdout.contains("\"alarms\":[]"), "{diff_stdout}");
    assert!(diff_stdout.contains("\"verified\":true"), "{diff_stdout}");

    let admin_socket = dir.path().join("admin.sock");
    let ready1 = dir.path().join("ready1.json");
    let mut serve1 = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                v1_s,
                "--data",
                live_data.to_str().ok_or("live_data")?,
                "--port",
                "0",
                "--bind",
                "127.0.0.1",
                "--admin-socket",
                admin_socket.to_str().ok_or("sock")?,
                "--ready-file",
                ready1.to_str().ok_or("ready1")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let port1 = wait_for_ready_port(&ready1, &mut serve1)?;
    assert_eq!(http_get_text(port1, "/bump")?.1, "1");
    assert_eq!(http_get_text(port1, "/bump")?.1, "2");
    assert_eq!(http_get_text(port1, "/read")?.1, "v1:2");

    let export_file = dir.path().join("state.moex");
    let fetch_out = Command::new(mo_bin())
        .args([
            "fetch",
            "--admin-socket",
            admin_socket.to_str().ok_or("sock")?,
            "--export",
            "state",
            "--out",
            export_file.to_str().ok_or("moex")?,
        ])
        .output()?;
    assert!(
        fetch_out.status.success(),
        "mo fetch failed: {}",
        String::from_utf8_lossy(&fetch_out.stderr)
    );

    let rehearse_out = Command::new(mo_bin())
        .args([
            "rehearse",
            "--artifact",
            export_file.to_str().ok_or("moex")?,
            "--old-bundle",
            v1_s,
            "--candidate",
            v2_s,
            "--migrate-file",
            mig_s,
            "--migrate",
            "MigrateV2.upgrade",
            "--json",
        ])
        .output()?;
    let rehearse_stdout = String::from_utf8_lossy(&rehearse_out.stdout);
    assert!(
        rehearse_out.status.success(),
        "mo rehearse --migrate-file failed: stdout={rehearse_stdout} stderr={}",
        String::from_utf8_lossy(&rehearse_out.stderr)
    );
    assert!(
        rehearse_stdout.contains("\"state_valid\":true"),
        "unexpected rehearse stdout: {rehearse_stdout}"
    );

    let push1 = Command::new(mo_bin())
        .args([
            "push",
            v2_s,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock")?,
            "--migrate-file",
            mig_s,
            "--migrate",
            "MigrateV2.upgrade",
            "--json",
        ])
        .output()?;
    let push1_stdout = String::from_utf8_lossy(&push1.stdout);
    assert!(
        push1.status.success(),
        "mo push --migrate-file failed: stdout={push1_stdout} stderr={}",
        String::from_utf8_lossy(&push1.stderr)
    );
    assert!(
        push1_stdout.contains("\"status\":\"accepted\""),
        "unexpected push1 stdout: {push1_stdout}"
    );

    wait_for_http_body(port1, "/read", "migrated:2")?;

    let push_clean_again = Command::new(mo_bin())
        .args([
            "push",
            v2_s,
            "--admin-socket",
            admin_socket.to_str().ok_or("sock")?,
            "--json",
        ])
        .output()?;
    let push_clean_stdout = String::from_utf8_lossy(&push_clean_again.stdout);
    assert!(
        push_clean_again.status.success(),
        "clean re-push failed: stdout={push_clean_stdout} stderr={}",
        String::from_utf8_lossy(&push_clean_again.stderr)
    );
    assert!(
        push_clean_stdout.contains("\"status\":\"already_active\""),
        "persisted bundle must match clean v2 digest (already_active): {push_clean_stdout}"
    );

    let exit1 = serve1.terminate_and_wait()?;
    assert!(exit1.success(), "serve1 stop failed: {exit1}");

    let ready2 = dir.path().join("ready2.json");
    let mut serve2 = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                "--data",
                live_data.to_str().ok_or("live_data")?,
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
    assert_eq!(http_get_text(port2, "/read")?.1, "migrated:2");
    assert_eq!(http_get_text(port2, "/bump")?.1, "3");
    assert_eq!(http_get_text(port2, "/read")?.1, "migrated:3");
    let exit2 = serve2.terminate_and_wait()?;
    assert!(exit2.success(), "serve2 stop failed: {exit2}");

    let ready3 = dir.path().join("ready3.json");
    let mut off1 = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                v1_s,
                "--data",
                offline_data.to_str().ok_or("offline_data")?,
                "--port",
                "0",
                "--bind",
                "127.0.0.1",
                "--ready-file",
                ready3.to_str().ok_or("ready3")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let port3 = wait_for_ready_port(&ready3, &mut off1)?;
    assert_eq!(http_get_text(port3, "/bump")?.1, "1");
    let exit3 = off1.terminate_and_wait()?;
    assert!(exit3.success(), "off1 stop failed: {exit3}");

    let ready4 = dir.path().join("ready4.json");
    let mut off2 = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                v2_s,
                "--data",
                offline_data.to_str().ok_or("offline_data")?,
                "--port",
                "0",
                "--bind",
                "127.0.0.1",
                "--upgrade",
                "--migrate-file",
                mig_s,
                "--migrate",
                "MigrateV2.upgrade",
                "--ready-file",
                ready4.to_str().ok_or("ready4")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let port4 = wait_for_ready_port(&ready4, &mut off2)?;
    assert_eq!(http_get_text(port4, "/read")?.1, "migrated:1");
    let exit4 = off2.terminate_and_wait()?;
    assert!(exit4.success(), "off2 stop failed: {exit4}");

    let ready5 = dir.path().join("ready5.json");
    let mut off3 = ChildGuard::new(
        Command::new(mo_bin())
            .args([
                "serve",
                v2_s,
                "--data",
                offline_data.to_str().ok_or("offline_data")?,
                "--port",
                "0",
                "--bind",
                "127.0.0.1",
                "--ready-file",
                ready5.to_str().ok_or("ready5")?,
                "--unconfined",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let port5 = wait_for_ready_port(&ready5, &mut off3)?;
    assert_eq!(http_get_text(port5, "/read")?.1, "migrated:1");
    let exit5 = off3.terminate_and_wait()?;
    assert!(exit5.success(), "off3 stop failed: {exit5}");
    Ok(())
}

#[test]
fn migrate_file_negative_cases_are_rejected_cleanly() -> TestResult<()> {
    let dir = TempDir::new("df013-migrate-neg")?;
    let v1_dir = dir.path().join("v1");
    let v2_dir = dir.path().join("v2");
    let leak_dir = dir.path().join("leak");
    let mig_dir = dir.path().join("migrations");
    for d in [&v1_dir, &v2_dir, &leak_dir, &mig_dir] {
        fs::create_dir_all(d)?;
    }

    let v1 = v1_dir.join("main.mo");
    fs::write(
        &v1,
        "module Main\nstruct S1\n  n: Int\nend\ndurable actor A\n  state S1 = S1(n: 0)\n  calls get\nend\nfn get(s: S1, _t: Time) : Int\n  s.n\nend\n",
    )?;
    let v2 = v2_dir.join("main.mo");
    fs::write(
        &v2,
        "module Main\nexpose S2(..)\nstruct S2\n  n: Int\n  tag: Text\nend\ndurable actor A\n  state S2 = S2(n: 0, tag: \"a\")\n  calls get\nend\nfn get(s: S2, _t: Time) : Int\n  s.n\nend\n",
    )?;
    let leak = leak_dir.join("main.mo");
    fs::write(
        &leak,
        "module Main\nuse MigrateV2\nexpose S2(..)\nstruct S2\n  n: Int\n  tag: Text\nend\ndurable actor A\n  state S2 = S2(n: 0, tag: \"a\")\n  calls get\nend\nfn get(s: S2, _t: Time) : Int\n  s.n\nend\n",
    )?;
    let bad_sig = mig_dir.join("bad_sig.mo");
    fs::write(
        &bad_sig,
        "module MigrateV2\nuse Main{S2}\nfn upgrade(n: Int) : S2\n  S2(n: n, tag: \"bad\")\nend\n",
    )?;
    let good_mig = mig_dir.join("good.mo");
    fs::write(
        &good_mig,
        "module MigrateV2\nuse UpgradeOld\nuse Main{S2}\nfn upgrade(old: UpgradeOld.S1) : S2\n  S2(n: old.n, tag: \"ok\")\nend\n",
    )?;

    let v1_s = v1.to_str().ok_or("v1")?;
    let v2_s = v2.to_str().ok_or("v2")?;
    let leak_s = leak.to_str().ok_or("leak")?;
    let bad_sig_s = bad_sig.to_str().ok_or("bad_sig")?;
    let good_mig_s = good_mig.to_str().ok_or("good_mig")?;
    let missing_s = mig_dir.join("missing.mo");
    let missing_s = missing_s.to_str().ok_or("missing")?;

    let no_migrate_flag = Command::new(mo_bin())
        .args([
            "check",
            v2_s,
            "--upgrade-from",
            v1_s,
            "--migrate-file",
            good_mig_s,
        ])
        .output()?;
    assert_eq!(no_migrate_flag.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&no_migrate_flag.stderr)
            .contains("--migrate-file needs --migrate Module.function")
    );

    let missing_file = Command::new(mo_bin())
        .args([
            "check",
            v2_s,
            "--upgrade-from",
            v1_s,
            "--migrate-file",
            missing_s,
            "--migrate",
            "MigrateV2.upgrade",
        ])
        .output()?;
    assert_eq!(missing_file.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing_file.stderr).contains("could not read migration file")
    );

    let bad_sig_out = Command::new(mo_bin())
        .args([
            "check",
            v2_s,
            "--upgrade-from",
            v1_s,
            "--migrate-file",
            bad_sig_s,
            "--migrate",
            "MigrateV2.upgrade",
            "--json",
        ])
        .output()?;
    assert_eq!(bad_sig_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&bad_sig_out.stdout).contains("\"code\":\"E1422\""),
        "expected E1422: {}",
        String::from_utf8_lossy(&bad_sig_out.stdout)
    );

    let leak_out = Command::new(mo_bin())
        .args([
            "check",
            leak_s,
            "--upgrade-from",
            v1_s,
            "--migrate-file",
            good_mig_s,
            "--migrate",
            "MigrateV2.upgrade",
        ])
        .output()?;
    assert_eq!(
        leak_out.status.code(),
        Some(1),
        "candidate importing external migration module must be rejected"
    );
    Ok(())
}
