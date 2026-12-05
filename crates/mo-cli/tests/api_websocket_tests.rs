#![forbid(unsafe_code)]
#![cfg(unix)]

mod support;

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PROGRAM: &str = r##"module Main
use Api

api
  get "/chat" join
  post "/chat/say" say
  post "/shout" shout
end

fn join(req: Api.Request) : Api.Response
  return Api.text_response(403, "no key") if req.query_param("key") != Some("k")
  Api.websocket(["room"], "/chat/say?as=#{either(req.query_param("as"))}")
end

fn say(req: Api.Request) : Api.Response
  if req.header("Content-Type") == Some("application/octet-stream")
    return Api.response(200, [("Content-Type", "application/octet-stream")], req.body)
  end
  text = either(req.text)
  return Api.no_content() if text == "quiet"
  return Api.text_response(200, "pong") if text == "ping"
  who = either(req.query_param("as"))
  Api.text_response(200, "echo:#{text}").with_sse_publish("room", None, "#{who}:#{text}")
end

fn shout(req: Api.Request) : Api.Response
  Api.no_content().with_sse_publish("room", Some("shout"), either(req.text))
end

fn either(value: Option(Text)) : Text
  case value
    Some(text): text
    None: ""
  end
end

test "a socket is a get that upgrades and a post for each message"
  joined = ApiTest.send(Main, Api.get("/chat?key=k&as=ada"))
  assert joined.status == 101
  assert joined.header("X-Mo-Websocket") == None
  assert joined.effects == [
    Api.WebSocketUpgrade(
      topics: ["room"],
      to: "/chat/say?as=ada",
      on_connect: None,
      on_close: None
    )
  ]
  assert joined.sse_subscribe_topics == ["room"]
  assert ApiTest.send(Main, Api.get("/chat")).status == 403
  said = ApiTest.send(Main, Api.post("/chat/say?as=ada").with_text("hi"))
  assert said.text == "echo:hi"
  assert said.sse_published_events.map(fn(event) event.data end) == ["ada:hi"]
end
"##;

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = support::stop_server(&mut self.0);
    }
}

fn serve(dir: &Path) -> Result<(Server, u16), Box<dyn Error>> {
    let child = Command::new(env!("CARGO_BIN_EXE_mo"))
        .args(["serve", "main.mo", "--data", "data", "--port", "0"])
        .args(["--ready-file", "ready.json", "--admin-socket", "admin.sock"])
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let server = Server(child);
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(dir.join("ready.json"))
            && let Some(at) = raw.find("\"port\":")
        {
            let digits: String = raw[at + 7..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            return Ok((server, digits.parse()?));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err("mo serve did not become ready".into())
}

fn open(port: u16, target: &str, headers: &str) -> Result<(TcpStream, String), Box<dyn Error>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    write!(
        stream,
        "GET {target} HTTP/1.1\r\nHost: localhost:{port}\r\n{headers}\r\n"
    )?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    Ok((stream, String::from_utf8(head)?))
}

const UPGRADE: &str = "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
                       Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";

fn send(stream: &mut TcpStream, first: u8, payload: &[u8]) -> Result<(), Box<dyn Error>> {
    let mask = [3u8, 5, 7, 11];
    let mut frame = vec![first, 0x80 | u8::try_from(payload.len())?];
    frame.extend_from_slice(&mask);
    frame.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
    Ok(stream.write_all(&frame)?)
}

fn receive(stream: &mut TcpStream) -> Result<(u8, Vec<u8>), Box<dyn Error>> {
    let mut head = [0u8; 2];
    stream.read_exact(&mut head)?;
    let mut payload = vec![0u8; usize::from(head[1])];
    stream.read_exact(&mut payload)?;
    Ok((head[0], payload))
}

fn text(stream: &mut TcpStream) -> Result<String, Box<dyn Error>> {
    match receive(stream)? {
        (0x81, payload) => Ok(String::from_utf8(payload)?),
        (first, payload) => Err(format!("frame {first:#x} {payload:?}").into()),
    }
}

#[test]
fn a_websocket_answers_each_message_and_hears_what_is_published() -> Result<(), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("mo-websocket-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("data"))?;
    fs::write(dir.join("main.mo"), PROGRAM)?;
    let tested = Command::new(env!("CARGO_BIN_EXE_mo"))
        .args(["test", "main.mo"])
        .current_dir(&dir)
        .output()?;
    let report = String::from_utf8_lossy(&tested.stdout);
    assert!(report.contains("1 passed, 0 failed"), "{report}");

    let (_server, port) = serve(&dir)?;
    let (mut ada, head) = open(port, "/chat?key=k&as=ada", UPGRADE)?;
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    assert!(
        head.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n"),
        "the accept value RFC 6455 gives for this key: {head}"
    );
    assert!(!head.to_ascii_lowercase().contains("x-mo-"), "{head}");
    let (mut bob, _) = open(port, "/chat?key=k&as=bob", UPGRADE)?;

    send(&mut ada, 0x81, b"hi")?;
    assert_eq!(text(&mut ada)?, "ada:hi");
    assert_eq!(text(&mut ada)?, "echo:hi");
    assert_eq!(text(&mut bob)?, "ada:hi");

    send(&mut bob, 0x01, b"in ")?;
    send(&mut bob, 0x89, b"still there?")?;
    send(&mut bob, 0x80, b"pieces")?;
    assert_eq!(receive(&mut bob)?, (0x8A, b"still there?".to_vec()));
    assert_eq!(text(&mut bob)?, "bob:in pieces");
    assert_eq!(text(&mut bob)?, "echo:in pieces");
    assert_eq!(text(&mut ada)?, "bob:in pieces");

    send(&mut ada, 0x81, b"quiet")?;
    let mut poster = TcpStream::connect(("127.0.0.1", port))?;
    poster.write_all(
        b"POST /shout HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\nConnection: close\r\n\r\nLOUD",
    )?;
    let mut posted = String::new();
    poster.read_to_string(&mut posted)?;
    assert!(posted.starts_with("HTTP/1.1 204 "), "{posted}");
    assert_eq!(text(&mut ada)?, "LOUD", "no reply came for quiet");
    assert_eq!(text(&mut bob)?, "LOUD");

    send(&mut bob, 0x82, &[1, 2, 255, 0])?;
    assert_eq!(receive(&mut bob)?, (0x82, vec![1, 2, 255, 0]));
    send(&mut bob, 0x83, &[1, 2, 3])?;
    assert_eq!(receive(&mut bob)?, (0x88, 1003u16.to_be_bytes().to_vec()));
    send(&mut ada, 0x88, &1000u16.to_be_bytes())?;
    assert_eq!(receive(&mut ada)?, (0x88, 1000u16.to_be_bytes().to_vec()));
    let mut rest = Vec::new();
    assert_eq!(ada.read_to_end(&mut rest)?, 0, "the server closes after");

    let mut crowd = Vec::new();
    for _ in 0..200 {
        crowd.push(open(port, "/chat?key=k", UPGRADE)?.0);
    }
    for socket in &mut crowd {
        for _ in 0..5 {
            send(socket, 0x81, b"ping")?;
        }
    }
    for socket in &mut crowd {
        for _ in 0..5 {
            assert_eq!(text(socket)?, "pong", "a busy server keeps every socket");
        }
    }
    drop(crowd);

    let refused = |target: &str, headers: &str| open(port, target, headers).map(|(_, head)| head);
    let head = refused("/chat?as=eve", UPGRADE)?;
    assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
    let head = refused("/chat?key=k", "Connection: close\r\n")?;
    assert!(
        head.starts_with("HTTP/1.1 426 ") && head.contains("Upgrade: websocket\r\n"),
        "{head}"
    );
    let head = refused(
        "/chat?key=k",
        &format!("{UPGRADE}Origin: https://elsewhere.example\r\n"),
    )?;
    assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
    let head = refused(
        "/chat?key=k",
        &format!("{UPGRADE}Origin: http://localhost:{port}\r\n"),
    )?;
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    Ok(())
}
