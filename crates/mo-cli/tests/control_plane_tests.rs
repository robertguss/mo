#![forbid(unsafe_code)]

mod support;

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

fn http_get_with_headers(
    port: u16,
    method: &str,
    path: &str,
    host_header: &str,
    extra_headers: &[(&str, &str)],
) -> Result<(u16, String, Vec<u8>), Box<dyn Error>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host_header}\r\n");
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes())?;
    stream.flush()?;
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp)?;
    let sep = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("missing HTTP header separator")?;
    let head = std::str::from_utf8(&resp[..sep])?.to_string();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .ok_or("missing status")?
        .parse()?;
    Ok((status, head, resp[sep + 4..].to_vec()))
}

fn http_get(port: u16, method: &str, path: &str) -> Result<(u16, Vec<u8>), Box<dyn Error>> {
    let host = format!("127.0.0.1:{port}");
    let (status, _head, body) = http_get_with_headers(port, method, path, &host, &[])?;
    Ok((status, body))
}

#[cfg(unix)]
fn unix_get(socket: &Path, path: &str) -> Result<(u16, Vec<u8>), Box<dyn Error>> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(&req.as_bytes()[..1])?;
    std::thread::sleep(Duration::from_millis(75));
    stream.write_all(&req.as_bytes()[1..])?;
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
        let _ = support::stop_server(&mut self.0);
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
                "--unconfined",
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

        let (st, boom) = http_get_with_headers(
            port,
            "GET",
            "/boom",
            &format!("127.0.0.1:{port}"),
            &[("Authorization", "Bearer ctrl-secret-token-777")],
        )
        .map(|(s, _, b)| (s, b))?;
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
            trace_raw.starts_with(b"MOTR\x02"),
            "trace magic over admin socket"
        );
        assert!(
            trace_raw
                .windows(b"ctrl-secret-token-777".len())
                .any(|w| w == b"ctrl-secret-token-777"),
            "unix admin socket trace must preserve full replay fidelity"
        );

        let (st, html_head, html) =
            http_get_with_headers(port, "GET", "/__mo", &format!("127.0.0.1:{port}"), &[])?;
        assert_eq!(st, 200);
        assert!(
            html_head.contains("Content-Security-Policy:"),
            "{html_head}"
        );
        let html_str = String::from_utf8_lossy(&html);
        assert!(html_str.contains("Mo Living Inspector"));
        assert!(html_str.contains("const esc ="));

        let (st, head, payload) = http_get_with_headers(
            port,
            "GET",
            "/__mo/status.json",
            &format!("localhost:{port}"),
            &[],
        )?;
        assert_eq!(st, 200);
        assert!(head.contains("Cache-Control: no-store"), "{head}");
        let inspector_status = String::from_utf8(payload)?;
        for expected in [
            "\"mode\":\"api\"",
            "\"total_errors\":1",
            "POST /bump",
            "GET /boom",
        ] {
            assert!(inspector_status.contains(expected), "{inspector_status}");
        }
        let (st, actors) = http_get(port, "GET", "/__mo/actors.json")?;
        assert_eq!(st, 200);
        assert!(String::from_utf8(actors)?.contains("\"title\":\"Counter\""));
        let (st, traces) = http_get(port, "GET", "/__mo/traces.json")?;
        assert_eq!(st, 200);
        assert!(String::from_utf8(traces)?.contains("\"path\":\"/boom\""));
        let (st, _) = http_get(port, "POST", "/__mo/status.json")?;
        assert_eq!(st, 405);
        let (st, _) = http_get(port, "GET", "/__mo/traces/999.motrace")?;
        assert_eq!(st, 404);

        let (bad_host_st, _, _) =
            http_get_with_headers(port, "GET", "/__mo", "evil.example.com", &[])?;
        assert_eq!(
            bad_host_st, 403,
            "DNS-rebinding Host header on /__mo must return 403"
        );

        let (st, mo_trace) = http_get(port, "GET", "/__mo/traces/1.motrace")?;
        assert_eq!(st, 200);
        assert!(mo_trace.starts_with(b"MOTR\x02"));
        assert!(
            !mo_trace
                .windows(b"ctrl-secret-token-777".len())
                .any(|w| w == b"ctrl-secret-token-777"),
            "HTTP /__mo trace must redact Authorization credentials"
        );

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
        assert!(push_out.contains("\"status\":\"accepted\""), "{push_out}");
        assert!(push_out.contains("\"ordinal\":\"1\""), "{push_out}");

        let (st, v2) = http_get(port, "GET", "/version")?;
        assert_eq!(st, 200);
        assert_eq!(String::from_utf8_lossy(&v2), "\"v2\"");
        let (st, count_after_push) = http_get(port, "GET", "/count")?;
        assert_eq!(st, 200);
        assert_eq!(String::from_utf8_lossy(&count_after_push), "\"2\"");
        guard.0.kill()?;
        guard.0.wait()?;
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

#[test]
#[cfg(unix)]
fn api_admin_inspects_nested_views_of_live_in_memory_actor_state() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("memory-inspector")?;
    let source = dir.join("main.mo");
    let ready = dir.join("ready.json");
    let socket = dir.join("admin.sock");
    fs::write(
        &source,
        r##"module Main
use Inspect

actor Counter
  state Int = 0
  calls bump
end

fn bump(value: Int, _now: Time) : (Int, Int)
  (value + 1, value + 1)
end

fn inspect_view(value: Int) : Inspect.InspectView
  Inspect.tree("Counter", [
    Inspect.summary("count: \"#{value}\"\nnext"),
    Inspect.table("Records", ["key", "count"], [["first", "#{value}"], ["other", "0"]]),
    Inspect.key_values("Details", [("unicode", "café"), ("tab", "a\tb")]),
    Inspect.diff("initial", "#{value}")
  ])
end

api
  actor counter: Counter
  post "/bump" increase
end

fn increase(counter: Counter) : Int
  counter.bump
end
"##,
    )?;
    let child = Command::new(mo_bin())
        .args(["serve", "--port", "0", "--unconfined", "--data"])
        .arg(&dir)
        .arg("--ready-file")
        .arg(&ready)
        .arg("--admin-socket")
        .arg(&socket)
        .arg(&source)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut guard = ChildGuard(child);
    let port = wait_ready_port(&mut guard.0, &ready)?;
    assert_eq!(http_get(port, "POST", "/bump")?, (200, b"1".to_vec()));
    let (status, payload) = unix_get(&socket, "/actors")?;
    assert_eq!(status, 200);
    let body = String::from_utf8(payload)?;
    for expected in [
        r#""durable":false"#,
        r#""call_count":1"#,
        r#""kind":"tree","label":"Counter""#,
        r#""kind":"summary","text":"count: \"1\"\nnext""#,
        r#""columns":["key","count"],"rows":[["first","1"],["other","0"]]"#,
        r#""entries":[["unicode","café"],["tab","a\tb"]]"#,
        r#""kind":"diff","before":"initial","after":"1""#,
    ] {
        assert!(body.contains(expected), "missing {expected:?} in {body}");
    }
    drop(guard);
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn inspector_refuses_non_loopback_bind() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("insp-nonloopback")?;
    let main_mo = dir.join("main.mo");
    fs::write(&main_mo, api_source("v1"))?;
    let out = Command::new(mo_bin())
        .args([
            "serve",
            "--bind",
            "0.0.0.0",
            "--port",
            "0",
            "--inspector",
            "--data",
        ])
        .arg(&dir)
        .arg(&main_mo)
        .output()?;
    assert!(!out.status.success());
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("loopback"),
        "expected loopback refusal, got:\n{stderr}"
    );
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
