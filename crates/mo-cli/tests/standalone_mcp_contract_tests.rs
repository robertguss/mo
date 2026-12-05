#![forbid(unsafe_code)]
#![cfg(unix)]

use std::error::Error;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};

const IO_TIMEOUT: Duration = Duration::from_secs(10);
const SOURCE: &str = "module Counter\n\ndurable actor Counter\n  state Int = 0\n  calls read\nend\n\nfn read(state: Int, _now: Time) : Text\n  state.to_text\nend\n";
const LABEL_TOOL: &str =
    "\nfn current_label(state: Int, _now: Time) : Text\n  state.to_text\nend\n";
const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"session-test","version":"1"}}}"#;
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const LIST_TOOLS: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("mo-mcp-{}", std::process::id()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct RunningChild(Child);

impl RunningChild {
    fn wait(&mut self, timeout: Duration) -> Result<ExitStatus, Box<dyn Error>> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err(format!("process {} did not exit within {timeout:?}", self.0.id()).into())
    }
}

impl Drop for RunningChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn mo() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mo"))
}

fn wait_ready(server: &mut RunningChild, ready: &Path, log: &Path) -> Result<u16, Box<dyn Error>> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(contents) = fs::read_to_string(ready)
            && let Some((_, port)) = contents.split_once("\"port\":")
            && let Some(port) = port
                .trim_start()
                .split(|c: char| !c.is_ascii_digit())
                .next()
            && let Ok(port) = port.parse::<u16>()
            && port != 0
        {
            return Ok(port);
        }
        if let Some(status) = server.0.try_wait()? {
            return Err(
                format!("server exited with {status}: {}", fs::read_to_string(log)?).into(),
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(format!("server was not ready: {}", fs::read_to_string(log)?).into())
}

fn request(
    port: u16,
    session: Option<&str>,
    payload: Option<&str>,
    status: &str,
) -> Result<(String, BufReader<TcpStream>), Box<dyn Error>> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut socket = TcpStream::connect_timeout(&address, IO_TIMEOUT)?;
    socket.set_read_timeout(Some(IO_TIMEOUT))?;
    socket.set_write_timeout(Some(IO_TIMEOUT))?;
    let (method, accept) = if payload.is_some() {
        ("POST", "application/json, text/event-stream")
    } else {
        ("GET", "text/event-stream")
    };
    write!(
        socket,
        "{method} /mcp HTTP/1.1\r\nHost: counter.test\r\nMCP-Protocol-Version: 2025-11-25\r\nAccept: {accept}\r\nConnection: close\r\n"
    )?;
    if let Some(session) = session {
        write!(socket, "MCP-Session-Id: {session}\r\n")?;
    }
    if let Some(body) = payload {
        write!(
            socket,
            "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )?;
    } else {
        socket.write_all(b"\r\n")?;
    }

    let mut stream = BufReader::new(socket);
    let mut head = String::new();
    let mut bounded = Read::take(&mut stream, 8_192);
    while !head.ends_with("\r\n\r\n") {
        if bounded.read_line(&mut head)? == 0 {
            return Err(format!("missing complete HTTP response headers: {head}").into());
        }
    }
    assert_eq!(head.split_whitespace().nth(1), Some(status), "{head}");
    Ok((head, stream))
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then(|| value.trim()))
}

fn body(stream: BufReader<TcpStream>) -> std::io::Result<String> {
    let mut text = String::new();
    stream.take(32_768).read_to_string(&mut text)?;
    Ok(text)
}

fn subscribe(port: u16, session: &str) -> Result<BufReader<TcpStream>, Box<dyn Error>> {
    let (head, stream) = request(port, Some(session), None, "200")?;
    assert_eq!(header(&head, "Content-Type"), Some("text/event-stream"));
    Ok(stream)
}

fn activate(candidate: &Path, admin: &Path, log: &Path) -> Result<(), Box<dyn Error>> {
    let mut push = RunningChild(
        mo().arg("push")
            .arg(candidate)
            .arg("--admin-socket")
            .arg(admin)
            .stdout(Stdio::null())
            .stderr(File::create(log)?)
            .spawn()?,
    );
    let status = push.wait(Duration::from_secs(60))?;
    assert!(
        status.success(),
        "mo push exited with {status}: {}",
        fs::read_to_string(log)?
    );
    Ok(())
}

#[test]
fn standalone_session_reconnects_and_receives_tool_change_on_activation()
-> Result<(), Box<dyn Error>> {
    let workspace = Workspace::new()?;
    let root = &workspace.0;
    for folder in ["data", "current", "candidate"] {
        fs::create_dir(root.join(folder))?;
    }
    let entry = root.join("current/counter.mo");
    let candidate = root.join("candidate/counter.mo");
    fs::write(&entry, SOURCE)?;
    fs::write(
        &candidate,
        SOURCE.replace("calls read", "calls read, current_label") + LABEL_TOOL,
    )?;
    let ready = root.join("ready.json");
    let admin = root.join("admin.sock");
    let log = root.join("serve.log");
    let mut server = RunningChild(
        mo().args([
            "serve",
            "--unconfined",
            "--port",
            "0",
            "--allow-host",
            "counter.test",
        ])
        .arg(&entry)
        .arg("--data")
        .arg(root.join("data"))
        .arg("--ready-file")
        .arg(&ready)
        .arg("--admin-socket")
        .arg(&admin)
        .stdout(Stdio::null())
        .stderr(File::create(&log)?)
        .spawn()?,
    );
    let port = wait_ready(&mut server, &ready, &log)?;
    assert_eq!(fs::metadata(&admin)?.permissions().mode() & 0o777, 0o600);

    let (head, response) = request(port, None, Some(INITIALIZE), "200")?;
    let session = header(&head, "MCP-Session-Id")
        .filter(|id| !id.is_empty())
        .ok_or("missing session ID")?;
    let initialized = body(response)?;
    assert!(
        initialized.contains(r#""protocolVersion":"2025-11-25""#),
        "{initialized}"
    );
    let (_, response) = request(port, Some(session), Some(INITIALIZED), "202")?;
    assert!(body(response)?.is_empty());
    let (_, response) = request(port, Some(session), Some(LIST_TOOLS), "200")?;
    let original = body(response)?;
    assert!(original.contains(r#""name":"read""#), "{original}");
    assert!(
        !original.contains(r#""name":"current_label""#),
        "{original}"
    );

    let mut first = subscribe(port, session)?;
    let mut active = subscribe(port, session)?;
    assert_eq!(
        first.read(&mut [0; 1])?,
        0,
        "the second subscription should close the first"
    );

    activate(&candidate, &admin, &root.join("push.log"))?;
    let mut event = String::new();
    let mut bounded = Read::take(&mut active, 4_096);
    bounded.read_line(&mut event)?;
    bounded.read_line(&mut event)?;
    assert!(
        event.starts_with("data: ") && event.ends_with("\n\n"),
        "{event:?}"
    );
    assert!(
        event.contains(r#""method":"notifications/tools/list_changed""#),
        "{event}"
    );

    drop(active);
    let mut reconnected = subscribe(port, session)?;
    let (_, response) = request(port, Some(session), Some(LIST_TOOLS), "200")?;
    let updated = body(response)?;
    assert!(updated.contains(r#""name":"read""#), "{updated}");
    assert!(updated.contains(r#""name":"current_label""#), "{updated}");

    let pid = Pid::from_raw(i32::try_from(server.0.id())?).ok_or("missing server PID")?;
    kill_process(pid, Signal::TERM)?;
    let status = server.wait(IO_TIMEOUT)?;
    assert!(
        status.success(),
        "server exited with {status}: {}",
        fs::read_to_string(&log)?
    );
    assert_eq!(
        reconnected.read(&mut [0; 1])?,
        0,
        "shutdown should close the stream"
    );
    Ok(())
}
