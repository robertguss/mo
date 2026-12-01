#![forbid(unsafe_code)]

//! End-to-end tests for the Phase 2 Unit 4 unified living control plane:
//! `durable actor` SQLite persistence across restarts, `api` `--admin-socket`,
//! `/__mo` inspector, Moldable `InspectView`, `mo push` hot-reload with actor
//! state preservation, and `DisplayInspectServer` draw-tree/hit-test queries.

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mo-ctrl-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn wait_ready_port(child: &mut Child, ready_file: &Path) -> Result<u16, Box<dyn Error>> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(ready_file)
            && let Some(pos) = text.find("\"port\":")
        {
            let rest = &text[pos + 7..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(port) = digits.parse::<u16>()
                && port > 0
            {
                return Ok(port);
            }
        }
        if let Some(status) = child.try_wait()? {
            let mut err = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                let _ = stderr.read_to_string(&mut err);
            }
            return Err(format!("mo serve exited early with {status}: {err}").into());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err("timed out waiting for mo serve ready file".into())
}

fn http_get(port: u16, method: &str, path: &str) -> Result<(u16, Vec<u8>), Box<dyn Error>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let req =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes())?;
    stream.flush()?;
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp)?;
    let sep = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("missing HTTP header separator")?;
    let head = std::str::from_utf8(&resp[..sep])?;
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .ok_or("missing status")?
        .parse()?;
    Ok((status, resp[sep + 4..].to_vec()))
}

#[cfg(unix)]
fn unix_get(socket: &Path, path: &str) -> Result<(u16, Vec<u8>), Box<dyn Error>> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes())?;
    stream.flush()?;
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp)?;
    let sep = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("missing unix HTTP separator")?;
    let head = std::str::from_utf8(&resp[..sep])?;
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .ok_or("missing status")?
        .parse()?;
    Ok((status, resp[sep + 4..].to_vec()))
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn api_source(version_label: &str) -> String {
    format!(
        r##"module Main
use Inspect

durable actor Counter
  state Int = 0
  calls bump, current
end

fn bump(s: Int, _now: Time) : (Int, Int)
  (s + 1, s + 1)
end

fn current(s: Int, _now: Time) : Text
  "#{{s}}"
end

fn inspect_view(s: Int) : Inspect.InspectView
  Inspect.table("Counter", ["value"], [["#{{s}}"]])
end

api
  port 8080
  actor counter: Counter
  post "/bump" handle_bump
  get "/count" handle_count
  get "/version" handle_version
  get "/boom" handle_boom
end

fn handle_bump(counter: Counter) : Text
  n = counter.bump
  "#{{n}}"
end

fn handle_count(counter: Counter) : Text
  counter.current
end

fn handle_version() : Text
  "{version_label}"
end

fn handle_boom() : Text
  stop "intentional boom"
end
"##
    )
}

#[cfg(unix)]
#[test]
fn durable_actor_admin_socket_inspector_moldable_and_mo_push() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("api")?;
    let data = dir.join("data");
    let v1_dir = dir.join("v1");
    let v2_dir = dir.join("v2");
    fs::create_dir_all(&data)?;
    fs::create_dir_all(&v1_dir)?;
    fs::create_dir_all(&v2_dir)?;
    let main_v1 = v1_dir.join("main.mo");
    let main_v2 = v2_dir.join("main.mo");
    fs::write(&main_v1, api_source("v1"))?;
    fs::write(&main_v2, api_source("v2"))?;

    let ready1 = dir.join("ready1.json");
    let sock1 = dir.join("admin1.sock");
    {
        let child = Command::new(mo_bin())
            .args([
                "serve",
                "--data",
                data.to_str().ok_or("utf8")?,
                "--port",
                "0",
                "--ready-file",
                ready1.to_str().ok_or("utf8")?,
                "--admin-socket",
                sock1.to_str().ok_or("utf8")?,
                "--inspector",
            ])
            .arg(&main_v1)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut guard = ChildGuard(child);
        let port = wait_ready_port(&mut guard.0, &ready1)?;

        let mode = fs::metadata(&sock1)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "admin socket must be mode 0600");

        let (st, b1) = http_get(port, "POST", "/bump")?;
        assert_eq!(st, 200);
        assert_eq!(String::from_utf8_lossy(&b1), "\"1\"");
        let (st, b2) = http_get(port, "POST", "/bump")?;
        assert_eq!(st, 200);
        assert_eq!(String::from_utf8_lossy(&b2), "\"2\"");
        let (st, v1) = http_get(port, "GET", "/version")?;
        assert_eq!(st, 200);
        assert_eq!(String::from_utf8_lossy(&v1), "\"v1\"");

        let (st, boom) = http_get(port, "GET", "/boom")?;
        assert_eq!(st, 500, "boom body: {}", String::from_utf8_lossy(&boom));

        let (st, status_body) = unix_get(&sock1, "/status")?;
        assert_eq!(st, 200);
        let status_str = String::from_utf8(status_body)?;
        assert!(status_str.contains("\"mode\":\"api\""), "{status_str}");
        assert!(status_str.contains("POST /bump"), "{status_str}");
        assert!(status_str.contains("\"durable\":true"), "{status_str}");

        let (st, actors_body) = unix_get(&sock1, "/actors/Main")?;
        assert_eq!(st, 200);
        let actors_str = String::from_utf8(actors_body)?;
        assert!(actors_str.contains("\"kind\":\"table\""), "{actors_str}");
        assert!(actors_str.contains("\"title\":\"Counter\""), "{actors_str}");
        assert!(actors_str.contains("[\"2\"]"), "{actors_str}");

        let (st, traces_body) = unix_get(&sock1, "/traces")?;
        assert_eq!(st, 200);
        let traces_str = String::from_utf8(traces_body)?;
        assert!(traces_str.contains("/boom"), "{traces_str}");

        let (st, trace_raw) = unix_get(&sock1, "/traces/1")?;
        assert_eq!(st, 200);
        assert!(
            trace_raw.starts_with(b"MOTR\x01"),
            "trace magic over admin socket"
        );

        let (st, html) = http_get(port, "GET", "/__mo")?;
        assert_eq!(st, 200);
        assert!(String::from_utf8_lossy(&html).contains("Mo Living Inspector"));
        let (st, mo_trace) = http_get(port, "GET", "/__mo/traces/1.motrace")?;
        assert_eq!(st, 200);
        assert!(mo_trace.starts_with(b"MOTR\x01"));

        let push = Command::new(mo_bin())
            .args([
                "push",
                main_v2.to_str().ok_or("utf8")?,
                "--admin-socket",
                sock1.to_str().ok_or("utf8")?,
                "--json",
            ])
            .output()?;
        let push_out = String::from_utf8_lossy(&push.stdout);
        assert!(
            push.status.success(),
            "mo push api failed: {push_out} {}",
            String::from_utf8_lossy(&push.stderr)
        );
        assert!(push_out.contains("\"ok\":true"), "{push_out}");
        assert!(push_out.contains("\"generation\":2"), "{push_out}");

        let (st, v2) = http_get(port, "GET", "/version")?;
        assert_eq!(st, 200);
        assert_eq!(String::from_utf8_lossy(&v2), "\"v2\"");
        let (st, count_after_push) = http_get(port, "GET", "/count")?;
        assert_eq!(st, 200);
        assert_eq!(String::from_utf8_lossy(&count_after_push), "\"2\"");
    }

    let ready2 = dir.join("ready2.json");
    let child2 = Command::new(mo_bin())
        .args([
            "serve",
            "--data",
            data.to_str().ok_or("utf8")?,
            "--port",
            "0",
            "--ready-file",
            ready2.to_str().ok_or("utf8")?,
        ])
        .arg(&main_v2)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut guard2 = ChildGuard(child2);
    let port2 = wait_ready_port(&mut guard2.0, &ready2)?;

    let (st, count_restarted) = http_get(port2, "GET", "/count")?;
    assert_eq!(st, 200);
    assert_eq!(
        String::from_utf8_lossy(&count_restarted),
        "\"2\"",
        "durable actor state must survive full process restart"
    );
    let (st, b3) = http_get(port2, "POST", "/bump")?;
    assert_eq!(st, 200);
    assert_eq!(String::from_utf8_lossy(&b3), "\"3\"");

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
