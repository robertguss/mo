#![forbid(unsafe_code)]

mod support;

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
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
    let dir = std::env::temp_dir().join(format!("mo-s1-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = support::stop_server(&mut self.0);
    }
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
        std::thread::sleep(Duration::from_millis(20));
    }
    Err("timed out waiting for mo serve ready file".into())
}

fn http_raw(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<(u16, String, Vec<u8>), Box<dyn Error>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2025-11-25\r\n"
    );
    if !body.is_empty() {
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()?;
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp)?;
    let sep = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("missing HTTP header separator")?;
    let resp_head = std::str::from_utf8(&resp[..sep])?.to_string();
    let status: u16 = resp_head
        .split_whitespace()
        .nth(1)
        .ok_or("missing status")?
        .parse()?;
    Ok((status, resp_head, resp[sep + 4..].to_vec()))
}

#[cfg(unix)]
#[test]
fn single_durable_actor_service_sqlite_restart_busy_75_and_stopped_69() -> Result<(), Box<dyn Error>>
{
    let dir = temp_dir("single-actor")?;
    let data = dir.join("data");
    fs::create_dir_all(&data)?;
    let main_mo = dir.join("main.mo");
    fs::write(
        &main_mo,
        r##"module Main

durable actor Solo
  state Int = 0
  calls inc, read, crash_now
end

fn inc(s: Int, _now: Time, d: Int) : (Int, Int)
  n = s + d
  (n, n)
end

fn read(s: Int, _now: Time) : Text
  "#{s}"
end

fn crash_now(_s: Int, _now: Time) : Text
  stop "boom"
end
"##,
    )?;

    let ready1 = dir.join("ready1.json");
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
            ])
            .arg(&main_mo)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut guard = ChildGuard(child);
        let port = wait_ready_port(&mut guard.0, &ready1)?;

        assert!(data.join("service.sqlite").exists());
        assert!(!data.join("actors").exists());

        let (st, _, inc_body) = http_raw(
            port,
            "POST",
            "/mcp",
            &[],
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"inc","arguments":{"d":"42"}}}"#,
        )?;
        assert_eq!(st, 200);
        let inc_str = String::from_utf8_lossy(&inc_body);
        assert!(inc_str.contains("42"), "{inc_str}");

        let busy = Command::new(mo_bin())
            .args([
                "serve",
                "--data",
                data.to_str().ok_or("utf8")?,
                "--port",
                "0",
            ])
            .arg(&main_mo)
            .output()?;
        assert_eq!(
            busy.status.code(),
            Some(75),
            "expected exit 75 store busy, stderr={}",
            String::from_utf8_lossy(&busy.stderr)
        );
        guard.0.kill()?;
        guard.0.wait()?;
    }

    let ready2 = dir.join("ready2.json");
    let mut server2 = Command::new(mo_bin())
        .args([
            "serve",
            "--data",
            data.to_str().ok_or("utf8")?,
            "--port",
            "0",
            "--ready-file",
            ready2.to_str().ok_or("utf8")?,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let port2 = wait_ready_port(&mut server2, &ready2)?;
    let (st, _, read_body) = http_raw(
        port2,
        "POST",
        "/mcp",
        &[],
        br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read","arguments":{}}}"#,
    )?;
    assert_eq!(st, 200);
    assert!(
        String::from_utf8_lossy(&read_body).contains("\"structuredContent\":{\"value\":\"42\"}"),
        "{}",
        String::from_utf8_lossy(&read_body)
    );

    for i in 1..=15 {
        let _ = http_raw(
            port2,
            "POST",
            "/mcp",
            &[],
            format!(
                r#"{{"jsonrpc":"2.0","id":{i},"method":"tools/call","params":{{"name":"crash_now","arguments":{{}}}}}}"#
            )
            .as_bytes(),
        );
        if let Some(status) = server2.try_wait()? {
            assert_eq!(status.code(), Some(69), "expected exit 69 after stop");
            let _ = fs::remove_dir_all(&dir);
            return Ok(());
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(s) = server2.try_wait()? {
            break s;
        }
        assert!(Instant::now() < deadline, "server did not exit with 69");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(69));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn actor_diagnostics_and_retired_names() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("diags")?;

    let write_case = |tag: &str, src: &str| -> Result<PathBuf, Box<dyn Error>> {
        let sub = dir.join(tag);
        fs::create_dir_all(&sub)?;
        let p = sub.join("main.mo");
        fs::write(&p, src)?;
        Ok(p)
    };

    let state_ok = write_case(
        "state_ok",
        r#"module Main
durable actor Box
  state Int = 7
  calls bump
end
fn bump(s: Int, _t: Time) : (Int, Int)
  (s + 1, s + 1)
end
test "Actor.state reads live and crashed states"
  b = Actor.start(Box)
  assert Actor.state(b) == Ok(7)
  assert b.bump == 8
  assert Actor.state(b) == Ok(8)
  Actor.crash(b)
  assert Actor.state(b) == Error(ServiceDown)
end
"#,
    )?;
    let out = Command::new(mo_bin()).arg("test").arg(&state_ok).output()?;
    assert!(
        out.status.success(),
        "Actor.state test failed: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let state_bad = write_case(
        "state_bad",
        r#"module Main
durable actor Box
  state Int = 7
  calls bump
end
fn bump(s: Int, _t: Time) : (Int, Int)
  (s + 1, s + 1)
end
fn sneak(b: Box) : Result(Int, SimulationError)
  Actor.state(b)
end
"#,
    )?;
    let out = Command::new(mo_bin())
        .arg("check")
        .arg(&state_bad)
        .output()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("E0098"));

    for (tag, src, code) in [
        (
            "svc",
            "module Main\nservice\n  state Int = 0\n  tools f\n  token from env \"TOK\"\nend\nfn f(s: Int, _t: Time) : Text\n  \"#{s}\"\nend\n",
            "E0031",
        ),
        (
            "sim",
            "module Main\nfn f() : Int\n  _s = Simulation.start(Main)\n  0\nend\n",
            "E0046",
        ),
    ] {
        let p = write_case(tag, src)?;
        let out = Command::new(mo_bin()).arg("check").arg(&p).output()?;
        assert_eq!(out.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(code),
            "{tag}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    for (tag, src) in [
        (
            "durable_only",
            "module Main\ndurable actor Solo\n  state Int = 0\n  calls ok\nend\nfn ok(s: Int, _t: Time) : Text\n  \"#{s}\"\nend\n",
        ),
        (
            "durable_main_param",
            "module Main\ndurable actor Solo\n  state Int = 0\n  calls tick\nend\nfn tick(s: Int, _t: Time) : (Int, Int)\n  (s + 1, s + 1)\nend\nfn main(solo: Solo) : Int\n  solo.tick\nend\n",
        ),
    ] {
        let p = write_case(tag, src)?;
        let bc = dir.join(format!("{tag}.bc"));
        let run_src = Command::new(mo_bin()).arg("run").arg(&p).output()?;
        assert_eq!(run_src.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&run_src.stderr).contains("E1408"),
            "{tag}: {}",
            String::from_utf8_lossy(&run_src.stderr)
        );

        let emit = Command::new(mo_bin())
            .arg("emit")
            .arg(&p)
            .arg("-o")
            .arg(&bc)
            .output()?;
        assert!(
            emit.status.success(),
            "{tag} emit: {}",
            String::from_utf8_lossy(&emit.stderr)
        );

        let run_bc = Command::new(mo_bin()).arg("run").arg(&bc).output()?;
        assert_eq!(run_bc.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&run_bc.stderr).contains("E1408"),
            "{tag}.bc: {}",
            String::from_utf8_lossy(&run_bc.stderr)
        );
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
