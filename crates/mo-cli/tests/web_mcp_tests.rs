#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn temp_dir(name: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "mo-web-mcp-{name}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

type HttpResponse = (u16, Vec<(String, String)>, Vec<u8>);

fn read_http_response<R: Read>(
    reader: &mut BufReader<R>,
) -> Result<HttpResponse, Box<dyn std::error::Error>> {
    let mut status_line = String::new();
    reader.read_line(&mut status_line)?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .ok_or("missing HTTP status")?
        .parse::<u16>()?;
    let mut headers = Vec::new();
    let mut content_len: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_len = val.parse::<usize>().ok();
            }
            if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
            headers.push((key, val));
        }
    }
    let body = if chunked {
        let mut out = Vec::new();
        loop {
            let mut size_line = String::new();
            reader.read_line(&mut size_line)?;
            let hex = size_line.trim().split(';').next().unwrap_or("");
            let size = usize::from_str_radix(hex, 16)?;
            if size == 0 {
                let mut trailer = String::new();
                reader.read_line(&mut trailer)?;
                break;
            }
            let mut buf = vec![0u8; size];
            reader.read_exact(&mut buf)?;
            out.extend_from_slice(&buf);
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf)?;
        }
        out
    } else if let Some(n) = content_len {
        let mut buf = vec![0u8; n];
        reader.read_exact(&mut buf)?;
        buf
    } else {
        Vec::new()
    };
    Ok((status, headers, body))
}

fn header_val<'a>(headers: &'a [(String, String)], key: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

fn wait_for_port(
    child: &mut std::process::Child,
    reader: &mut BufReader<std::process::ChildStdout>,
) -> Result<u16, Box<dyn std::error::Error>> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let Some(port_str) = line.trim().strip_prefix("PORT=") else {
        let mut err = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_string(&mut err);
        }
        return Err(format!("unexpected startup line: {line:?}\nstderr:\n{err}").into());
    };
    Ok(port_str.parse::<u16>()?)
}

#[test]
fn json_schema_disambiguates_cross_module_and_generic_recursive_defs()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = temp_dir("schema-defs")?;
    std::fs::write(
        dir.join("alpha.mo"),
        r#"module Alpha
expose Node(..)
struct Node
  alpha_val: Int
  next: Option(Node)
end
"#,
    )?;
    std::fs::write(
        dir.join("beta.mo"),
        r#"module Beta
expose Node(..)
struct Node
  beta_tag: Text
  child: Option(Node)
end
"#,
    )?;
    let main_path = dir.join("main.mo");
    std::fs::write(
        &main_path,
        r#"module Main
use Alpha
use Beta
use Json

enum BoxTree(T)
  Leaf(T)
  Fork(left: BoxTree(T), right: BoxTree(T))
end

struct Combined
  a: Alpha.Node
  b: Beta.Node
  ints: BoxTree(Int)
  texts: BoxTree(Text)
end

fn main(console: Console) : Int
  sch = Json.schema[Combined]()
  defs = case sch.get("$defs")
    Some(Json.Object(m)): m
    None | Some(_):
      console.print("missing $defs")
      return 1
  end
  if defs.size != 4
    console.print("unexpected defs size: #{defs.size} #{sch.to_text}")
    return 2
  end
  if not defs.has?("Alpha.Node") or not defs.has?("Beta.Node")
    console.print("missing module-qualified keys: #{sch.to_text}")
    return 3
  end
  if not defs.has?("Main.BoxTree_LInt_R") or not defs.has?("Main.BoxTree_LText_R")
    console.print("missing generic-qualified keys: #{sch.to_text}")
    return 4
  end
  alpha_def = defs.get("Alpha.Node") or return 5
  beta_def = defs.get("Beta.Node") or return 6
  if alpha_def.path("properties.alpha_val.type") != Some(Json.String("integer"))
    console.print("wrong Alpha.Node def")
    return 7
  end
  if beta_def.path("properties.beta_tag.type") != Some(Json.String("string"))
    console.print("wrong Beta.Node def")
    return 8
  end
  sample = Combined(
    a: Alpha.Node(alpha_val: 1, next: Some(Alpha.Node(alpha_val: 2, next: None))),
    b: Beta.Node(beta_tag: "x", child: Some(Beta.Node(beta_tag: "y", child: None))),
    ints: Fork(left: Leaf(1), right: Leaf(2)),
    texts: Fork(left: Leaf("hi"), right: Leaf("mo"))
  )
  decoded = Json.decode_strict[Combined](Json.encode(sample))
  if decoded != Ok(sample)
    console.print("round-trip failed")
    return 9
  end
  console.print("SCHEMA_DEFS_OK")
  0
end
"#,
    )?;

    let out = Command::new(mo_bin()).arg("run").arg(&main_path).output()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "schema defs test failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.contains("SCHEMA_DEFS_OK"), "stdout: {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn live_loopback_web_openapi_static_pubsub_and_mcp() -> Result<(), Box<dyn std::error::Error>> {
    let dir = temp_dir("web-mcp-live")?;
    std::fs::create_dir_all(dir.join("public"))?;
    std::fs::write(
        dir.join("public/bundle-a1b2c3d4.js"),
        "console.log('live');",
    )?;
    let main_path = dir.join("main.mo");
    std::fs::write(
        &main_path,
        r#"module Main
use HttpServer
use Mcp
use Web

struct EchoIn
  message: Text
end

struct EchoOut
  echoed: Text
end

struct App
  files: ReadFiles
  procs: Processes
  broker: Pid(Web.PubSubCmd(Text))
  stop_pid: Pid(Unit)
end

fn ignore_r[T, E](res: Result(T, E)) : Unit
  case res
    Ok(_): Unit
    Error(_): Unit
  end
end

fn main(console: Console, files: ReadFiles, http: HttpServer, procs: Processes) : Int
  broker = Web.pubsub_start[Text](procs) or stop "broker"
  (stop_pid, stop_mb) = Processes.open_mailbox[Unit](procs, 1) or stop "stop mb"
  app = App(files: files, procs: procs, broker: broker, stop_pid: stop_pid)

  mcp_srv = Mcp.server[App]("live-mcp", "1.0.0").tool[App, EchoIn, EchoOut, Text](
    "echo",
    "Echo text",
    fn(_a, args)
      Ok(EchoOut(echoed: "mcp:#{args.message}"))
    end
  )

  router = Web.new[App]()
    .wrap(Web.cors("https://live.test"))
    .post_json[App, EchoIn, EchoOut, Text](
      "/api/echo",
      "Echo JSON",
      fn(_a, _wctx, body)
        Ok(EchoOut(echoed: "web:#{body.message}"))
      end,
      fn(err) Web.domain_error(400, err) end
    )
    .post(
      "/api/broadcast",
      fn(a, wctx)
        msg = wctx.request.body_text or ""
        ignore_r(Web.pubsub_publish(a.broker, "live", msg))
        HttpServer.text(200, "sent")
      end
    )
    .sse(
      "/events",
      fn(a, _wctx, stream)
        case Processes.open_mailbox[Text](a.procs, 4)
          Error(_): stream.close
          Ok((sub_pid, sub_mb)):
            ignore_r(Web.pubsub_subscribe(a.procs, a.broker, "live", sub_pid))
            ignore_r(
              HttpServer.send(
                stream,
                HttpServer.SseEvent(event: Some("ready"), id: None, data: "ok")
              )
            )
            case sub_mb.receive(5.seconds)
              Ok(msg):
                ignore_r(
                  HttpServer.send(
                    stream,
                    HttpServer.SseEvent(event: Some("update"), id: Some("1"), data: msg)
                  )
                )
              Error(_): Unit
            end
            ignore_r(Web.pubsub_unsubscribe(a.broker, "live", sub_pid))
            sub_mb.close
            stream.close
        end
      end
    )
    .post("/mcp", Mcp.http_handler(mcp_srv))
    .post(
      "/shutdown",
      fn(a, _wctx)
        ignore_r(a.stop_pid.send(Unit))
        HttpServer.text(200, "bye")
      end
    )
    .static_dir("/assets", "public", fn(a) a.files end)
    .with_openapi("LiveDemo", "1.0.0")

  (port, srv) = Web.start(router, app, http, procs, HttpServer.config("127.0.0.1", 0)) or stop "start"
  console.print("PORT=#{port}")
  ignore_r(stop_mb.receive(30.seconds))
  stop_mb.close
  _ = HttpServer.shutdown(procs, srv, 5.seconds)
  _ = Web.pubsub_stop(procs, broker)
  0
end
"#,
    )?;

    let mut child = Command::new(mo_bin())
        .arg("run")
        .arg(&main_path)
        .current_dir(&dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().ok_or("missing stdout")?;
    let mut out_reader = BufReader::new(stdout);
    let port = wait_for_port(&mut child, &mut out_reader)?;

    let mut sock = TcpStream::connect(("127.0.0.1", port))?;
    sock.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(sock.try_clone()?);

    let echo_body = r#"{"message":"world"}"#;
    write!(
        sock,
        "POST /api/echo HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        echo_body.len(),
        echo_body
    )?;
    sock.flush()?;
    let (status, headers, body) = read_http_response(&mut reader)?;
    assert_eq!(status, 200);
    assert_eq!(
        header_val(&headers, "access-control-allow-origin"),
        Some("https://live.test")
    );
    assert_eq!(String::from_utf8_lossy(&body), r#"{"echoed":"web:world"}"#);

    write!(
        sock,
        "GET /openapi.json HTTP/1.1\r\nHost: localhost\r\n\r\n"
    )?;
    sock.flush()?;
    let (oa_status, _, oa_body) = read_http_response(&mut reader)?;
    assert_eq!(oa_status, 200);
    let oa_str = String::from_utf8_lossy(&oa_body);
    assert!(oa_str.contains(r#""openapi":"3.1.0""#), "oa: {oa_str}");
    assert!(oa_str.contains("/api/echo"), "oa: {oa_str}");

    write!(
        sock,
        "GET /assets/bundle-a1b2c3d4.js HTTP/1.1\r\nHost: localhost\r\n\r\n"
    )?;
    sock.flush()?;
    let (st_status, st_headers, st_body) = read_http_response(&mut reader)?;
    assert_eq!(st_status, 200);
    assert_eq!(String::from_utf8_lossy(&st_body), "console.log('live');");
    let etag = header_val(&st_headers, "etag")
        .ok_or("missing etag")?
        .to_string();

    write!(
        sock,
        "GET /assets/bundle-a1b2c3d4.js HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: {etag}\r\n\r\n"
    )?;
    sock.flush()?;
    let (nm_status, _, nm_body) = read_http_response(&mut reader)?;
    assert_eq!(nm_status, 304);
    assert!(nm_body.is_empty());

    let mcp_req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo","arguments":{"message":"hi"}}}"#;
    write!(
        sock,
        "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        mcp_req.len(),
        mcp_req
    )?;
    sock.flush()?;
    let (mcp_status, _, mcp_body) = read_http_response(&mut reader)?;
    assert_eq!(mcp_status, 200);
    let mcp_str = String::from_utf8_lossy(&mcp_body);
    assert!(mcp_str.contains(r#""echoed":"mcp:hi""#), "mcp: {mcp_str}");

    let mut sse_sock = TcpStream::connect(("127.0.0.1", port))?;
    sse_sock.set_read_timeout(Some(Duration::from_secs(10)))?;
    write!(sse_sock, "GET /events HTTP/1.1\r\nHost: localhost\r\n\r\n")?;
    sse_sock.flush()?;
    let mut sse_reader = BufReader::new(sse_sock);
    loop {
        let mut line = String::new();
        sse_reader.read_line(&mut line)?;
        if line == "\r\n" || line == "\n" {
            break;
        }
    }
    let mut ready_buf = String::new();
    while !ready_buf.contains("event: ready") {
        let mut line = String::new();
        let n = sse_reader.read_line(&mut line)?;
        assert!(n > 0, "unexpected EOF waiting for ready event");
        ready_buf.push_str(&line);
    }

    let bcast = "pubsub-payload";
    write!(
        sock,
        "POST /api/broadcast HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}",
        bcast.len(),
        bcast
    )?;
    sock.flush()?;
    let (bc_status, _, _) = read_http_response(&mut reader)?;
    assert_eq!(bc_status, 200);

    let mut ev_buf = String::new();
    while !ev_buf.contains("data: pubsub-payload") {
        let mut line = String::new();
        let n = sse_reader.read_line(&mut line)?;
        assert!(
            n > 0,
            "unexpected EOF waiting for pubsub SSE event: {ev_buf}"
        );
        ev_buf.push_str(&line);
    }
    assert!(ev_buf.contains("event: update"), "ev: {ev_buf}");
    drop(sse_reader);

    write!(
        sock,
        "POST /shutdown HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
    )?;
    sock.flush()?;
    let (sd_status, _, _) = read_http_response(&mut reader)?;
    assert_eq!(sd_status, 200);
    drop(reader);
    drop(sock);

    let status = child.wait()?;
    assert!(status.success(), "server exited with {status:?}");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
