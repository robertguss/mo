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
            return Err(format!("mo serve exited early with {status}").into());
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
