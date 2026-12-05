#![forbid(unsafe_code)]
#![cfg(unix)]

use std::error::Error;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};

const TIMEOUT: Duration = Duration::from_secs(10);
type TestResult<T> = Result<T, Box<dyn Error>>;

const SOURCE: &str = r#"module Counter

durable actor Counter
  state Int = 7
  calls read
end

api
  port 0
  actor counter: Counter
  mcp "/public-tools"
    Counter.read
  end
end

fn read(state: Int, _now: Time) : Text
  state.to_text
end
"#;

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"admin-stream-test","version":"1"}}}"#;
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const LIST_TOOLS: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;

struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(mut condition: impl FnMut() -> TestResult<bool>, action: &str) -> TestResult<()> {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if condition()? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(format!("timed out {action}").into())
}

fn request(
    socket: &Path,
    path: &str,
    session: Option<&str>,
    payload: Option<&str>,
    status: &str,
) -> TestResult<(String, BufReader<UnixStream>)> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let (method, accept) = match payload {
        Some(_) => ("POST", "application/json, text/event-stream"),
        None if path.starts_with("/mcp") => ("GET", "text/event-stream"),
        None => ("GET", "application/json"),
    };
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: {accept}\r\nMCP-Protocol-Version: 2025-11-25\r\nConnection: close\r\n"
    )?;
    if let Some(session) = session {
        write!(stream, "MCP-Session-Id: {session}\r\n")?;
    }
    if let Some(body) = payload {
        write!(
            stream,
            "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )?;
    } else {
        stream.write_all(b"\r\n")?;
    }
    let mut reader = BufReader::new(stream);
    let mut bounded = Read::take(&mut reader, 8_192);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if bounded.read_line(&mut head)? == 0 {
            return Err(format!("incomplete HTTP headers for {method} {path}: {head}").into());
        }
    }
    assert_eq!(head.split_whitespace().nth(1), Some(status), "{head}");
    Ok((head, reader))
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then(|| value.trim()))
}

fn body(reader: BufReader<UnixStream>) -> std::io::Result<String> {
    let mut text = String::new();
    reader.take(32_768).read_to_string(&mut text)?;
    Ok(text)
}

#[test]
fn api_admin_stream_keeps_admin_requests_available_until_shutdown() -> TestResult<()> {
    let root = std::env::temp_dir().join(format!("mo-ads-{}", std::process::id()));
    fs::create_dir(&root)?;
    let workspace = Workspace(root);
    let data = workspace.0.join("data");
    let source = workspace.0.join("counter.mo");
    let socket = workspace.0.join("admin.sock");
    let ready = workspace.0.join("ready.json");
    let log = workspace.0.join("server.log");
    fs::create_dir(&data)?;
    fs::write(&source, SOURCE)?;
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_mo"))
            .args(["serve", "--port", "0"])
            .arg(&source)
            .arg("--data")
            .arg(&data)
            .arg("--admin-socket")
            .arg(&socket)
            .arg("--ready-file")
            .arg(&ready)
            .stdout(Stdio::null())
            .stderr(File::create(&log)?)
            .spawn()?,
    );
    wait_for(
        || {
            if let Some(status) = server.0.try_wait()? {
                return Err(
                    format!("server exited with {status}: {}", fs::read_to_string(&log)?).into(),
                );
            }
            Ok(ready.is_file() && socket.exists())
        },
        "waiting for the admin socket",
    )?;

    let path = "/mcp?actor=Counter";
    let (head, response) = request(&socket, path, None, Some(INITIALIZE), "200")?;
    let session = header(&head, "MCP-Session-Id")
        .filter(|id| !id.is_empty())
        .ok_or("missing session ID")?;
    let response = body(response)?;
    assert!(response.contains(r#""listChanged":true"#), "{response}");
    let (_, response) = request(&socket, path, Some(session), Some(INITIALIZED), "202")?;
    assert!(body(response)?.is_empty());

    let (head, active) = request(&socket, path, Some(session), None, "200")?;
    assert_eq!(header(&head, "Content-Type"), Some("text/event-stream"));
    let (_, listing) = request(&socket, path, Some(session), Some(LIST_TOOLS), "200")?;
    let listing = body(listing)?;
    assert!(listing.contains(r#""name":"mo-overview""#), "{listing}");
    drop(active);

    let (head, mut reconnected) = request(&socket, path, Some(session), None, "200")?;
    assert_eq!(header(&head, "Content-Type"), Some("text/event-stream"));
    let (_, status) = request(&socket, "/status", None, None, "200")?;
    let status = body(status)?;
    assert!(status.contains(r#""mode":"api""#), "{status}");

    let pid = Pid::from_raw(i32::try_from(server.0.id())?).ok_or("missing server PID")?;
    kill_process(pid, Signal::TERM)?;
    wait_for(
        || {
            if let Some(status) = server.0.try_wait()? {
                assert!(
                    status.success(),
                    "server exited with {status}: {}",
                    fs::read_to_string(&log)?
                );
                return Ok(true);
            }
            Ok(false)
        },
        "draining the API admin server",
    )?;
    assert_eq!(reconnected.read(&mut [0; 1])?, 0);
    assert!(!socket.try_exists()?);
    Ok(())
}
