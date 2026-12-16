#![forbid(unsafe_code)]

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn temp_dir(name: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("mo_http_server_{name}_{nanos}"));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

type HttpResponseTuple = (u16, Vec<(String, String)>, Vec<u8>);

fn read_http_response<R: Read>(
    stream: &mut R,
) -> Result<HttpResponseTuple, Box<dyn std::error::Error>> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    let head_end = loop {
        let n = stream.read(&mut byte)?;
        if n == 0 {
            return Err("unexpected EOF reading HTTP response headers".into());
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break buf.len() - 4;
        }
    };
    let head_str = std::str::from_utf8(&buf[..head_end])?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().ok_or("missing status line")?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or("missing status code")?
        .parse()?;
    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let name = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            if name == "content-length" {
                content_length = Some(val.parse()?);
            } else if name == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
            headers.push((name, val));
        }
    }
    let body = if chunked {
        let mut out = Vec::new();
        let mut reader = BufReader::new(stream);
        loop {
            let mut size_line = String::new();
            reader.read_line(&mut size_line)?;
            let hex = size_line.trim().split(';').next().unwrap_or("");
            let len = usize::from_str_radix(hex, 16)?;
            if len == 0 {
                let mut trailer = String::new();
                reader.read_line(&mut trailer)?;
                break;
            }
            let mut chunk = vec![0u8; len];
            reader.read_exact(&mut chunk)?;
            out.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf)?;
        }
        out
    } else if let Some(len) = content_length {
        let mut out = vec![0u8; len];
        stream.read_exact(&mut out)?;
        out
    } else {
        let mut out = Vec::new();
        stream.read_to_end(&mut out)?;
        out
    };
    Ok((status, headers, body))
}

fn wait_for_port(
    child: &mut std::process::Child,
    stdout: &mut BufReader<std::process::ChildStdout>,
) -> Result<u16, Box<dyn std::error::Error>> {
    let mut line = String::new();
    let n = stdout.read_line(&mut line)?;
    if n == 0 {
        let mut err = String::new();
        if let Some(mut se) = child.stderr.take() {
            let _ = se.read_to_string(&mut err);
        }
        return Err(format!("server exited before printing bound port; stderr:\n{err}").into());
    }
    let trimmed = line.trim();
    let port_str = trimmed
        .strip_prefix("PORT=")
        .ok_or_else(|| format!("unexpected stdout: {trimmed}"))?;
    Ok(port_str.parse()?)
}

#[derive(Debug)]
struct AcceptAnyCert;

impl ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn masked_ws_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | opcode);
    match payload.len() {
        len @ 0..=125 => out.push(0x80 | (len as u8)),
        len @ 126..=0xffff => {
            out.push(0x80 | 126);
            out.extend_from_slice(&(len as u16).to_be_bytes());
        }
        len => {
            out.push(0x80 | 127);
            out.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ mask[i % 4]);
    }
    out
}

fn read_server_ws_frame<R: Read>(
    stream: &mut R,
) -> Result<(u8, Vec<u8>), Box<dyn std::error::Error>> {
    let mut head = [0u8; 2];
    stream.read_exact(&mut head)?;
    let opcode = head[0] & 0x0f;
    let len_tag = head[1] & 0x7f;
    let len = match len_tag {
        126 => {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext)?;
            usize::from(u16::from_be_bytes(ext))
        }
        127 => {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext)?;
            u64::from_be_bytes(ext) as usize
        }
        short => usize::from(short),
    };
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload)?;
    Ok((opcode, payload))
}

#[test]
fn real_loopback_http11_keepalive_chunked_streaming_sse_ws_and_limits()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = temp_dir("loopback")?;
    let main_mo = dir.join("main.mo");
    let source = r##"module Main
use HttpServer

fn ignore_res[T, E](res: Result(T, E)) : Unit
  case res
    Ok(_): Unit
    Error(_): Unit
  end
end

fn main(console: Console, http: HttpServer, procs: Processes)
  restricted = http.allow_bind("127.0.0.1", 0)
  case HttpServer.listen(restricted, HttpServer.config("0.0.0.0", 9999))
    Error(HttpServer.BindDenied(host: _, port: _)): Unit
    else: stop "expected BindDenied"
  end
  case HttpServer.listen(restricted, HttpServer.config("127.0.0.1", 18080))
    Error(HttpServer.BindDenied(host: _, port: _)): Unit
    else: stop "expected BindDenied on fixed port when only port 0 is allowed"
  end

  l1 = HttpServer.listen(http, HttpServer.config("127.0.0.1", 0)) or stop "listen l1"
  rebind_port = l1.port
  l1.close
  l2 = HttpServer.listen(http, HttpServer.config("127.0.0.1", rebind_port)) or stop "rebind after close failed"
  l2.close

  (done_pid, done_box) = Processes.open_mailbox[Unit](procs, 1) or stop "open"
  cfg = HttpServer.with_max_body(HttpServer.config("127.0.0.1", 0), 64)
  (port, srv) = HttpServer.start(restricted, procs, cfg, fn(ex)
    while true
      case HttpServer.request(ex)
        Error(HttpServer.BodyTooLarge(limit: lim)):
          ignore_res(HttpServer.respond(ex, HttpServer.text(413, "limit=#{lim}")))
          return Unit
        Error(_): return Unit
        Ok(req):
          case req.path
            "/echo":
              q = HttpServer.query_param(req, "name") or "none"
              body_s = HttpServer.body_text(req) or ""
              ignore_res(HttpServer.respond(ex, HttpServer.text(200, "#{req.method}|#{q}|#{body_s}")))
            "/upload-stream":
              case ex.body_reader
                Error(_): return Unit
                Ok(reader):
                  case HttpServer.read_all_chunks(reader, 5.seconds)
                    Error(HttpServer.BodyTooLarge(limit: lim)):
                      ignore_res(HttpServer.respond(ex, HttpServer.text(413, "stream-limit=#{lim}")))
                      return Unit
                    Error(_): return Unit
                    Ok(raw):
                      s = raw.decode_utf8 or ""
                      ignore_res(HttpServer.respond(ex, HttpServer.text(200, "streamed:#{s}")))
                  end
              end
            "/chunked-out":
              case ex.start_stream(200, [("content-type", "text/plain")])
                Error(_): return Unit
                Ok(writer):
                  ignore_res(writer.write_chunk("part1-".bytes))
                  ignore_res(writer.write_chunk("part2".bytes))
                  ignore_res(writer.finish)
              end
            "/sse":
              case ex.start_sse([])
                Error(_): return Unit
                Ok(sse):
                  ignore_res(HttpServer.send(sse, HttpServer.SseEvent(
                    event: Some("tick\r\nbad"),
                    id: Some("7"),
                    data: "a\nb\rc"
                  )))
                  ignore_res(sse.ping)
                  sse.close
                  return Unit
              end
            "/ws":
              case ex.upgrade_ws
                Error(_): return Unit
                Ok(ws):
                  while true
                    case ws.receive(5.seconds)
                      Ok(HttpServer.WsText(t)):
                        ignore_res(ws.send_text("ws:#{t}"))
                      Ok(HttpServer.WsBytes(b)):
                        ignore_res(ws.send_bytes(b))
                      Ok(HttpServer.WsClosed(code: _, reason: _)):
                        return Unit
                      Error(_):
                        return Unit
                    end
                  end
              end
            "/bad-header":
              case HttpServer.respond(ex, HttpServer.response(200, [("x-bad", "a\r\nb")], "".bytes))
                Error(HttpServer.ProtocolError(reason: _)):
                  ignore_res(HttpServer.respond(ex, HttpServer.text(500, "rejected-header")))
                else: Unit
              end
            "/quit":
              ignore_res(HttpServer.respond(ex, HttpServer.text(200, "bye")))
              ignore_res(done_pid.send(Unit))
              return Unit
            else:
              ignore_res(HttpServer.respond(ex, HttpServer.text(404, "not-found")))
          end
      end
    end
  end) or stop "start failed"

  console.print("PORT=#{port}")
  console.flush
  ignore_res(done_box.receive(10.seconds))
  done_box.close
  if not HttpServer.shutdown(procs, srv, 5.seconds)
    stop "shutdown failed"
  end
end
"##;
    std::fs::write(&main_mo, source)?;

    let mut child = Command::new(mo_bin())
        .args(["run", main_mo.to_str().ok_or("utf8 path")?])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut child_stdout = BufReader::new(child.stdout.take().ok_or("stdout")?);
    let port = wait_for_port(&mut child, &mut child_stdout)?;

    {
        let mut sock = TcpStream::connect(("127.0.0.1", port))?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        sock.set_write_timeout(Some(Duration::from_secs(5)))?;
        sock.write_all(
            b"POST /echo?name=hello%20mo HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 5\r\n\r\nfirst",
        )?;
        let (st1, hdrs1, body1) = read_http_response(&mut sock)?;
        assert_eq!(st1, 200);
        assert_eq!(String::from_utf8(body1)?, "POST|hello mo|first");
        assert!(
            hdrs1
                .iter()
                .any(|(k, v)| k == "connection" && v == "keep-alive")
        );

        sock.write_all(
            b"POST /echo?name=two HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n",
        )?;
        let (st2, _, body2) = read_http_response(&mut sock)?;
        assert_eq!(st2, 200);
        assert_eq!(String::from_utf8(body2)?, "POST|two|abcde");

        sock.write_all(b"GET /chunked-out HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")?;
        let (st3, hdrs3, body3) = read_http_response(&mut sock)?;
        assert_eq!(st3, 200);
        assert!(
            hdrs3
                .iter()
                .any(|(k, v)| k == "transfer-encoding" && v == "chunked")
        );
        assert_eq!(String::from_utf8(body3)?, "part1-part2");

        sock.write_all(
            b"POST /upload-stream HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 7\r\nConnection: close\r\n\r\npayload",
        )?;
        let (st4, _, body4) = read_http_response(&mut sock)?;
        assert_eq!(st4, 200);
        assert_eq!(String::from_utf8(body4)?, "streamed:payload");
    }

    {
        let mut sock = TcpStream::connect(("127.0.0.1", port))?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        sock.write_all(b"GET /sse HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")?;
        let (st, hdrs, body) = read_http_response(&mut sock)?;
        assert_eq!(st, 200);
        assert!(
            hdrs.iter()
                .any(|(k, v)| k == "content-type" && v == "text/event-stream")
        );
        assert_eq!(
            String::from_utf8(body)?,
            "event: tickbad\nid: 7\ndata: a\ndata: b\ndata: c\n\n: ping\n\n"
        );
    }

    {
        let mut sock = TcpStream::connect(("127.0.0.1", port))?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        sock.write_all(
            b"GET /ws HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        )?;
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            sock.read_exact(&mut b)?;
            head.push(b[0]);
        }
        let head_str = String::from_utf8(head)?;
        assert!(head_str.starts_with("HTTP/1.1 101 Switching Protocols\r\n"));
        assert!(head_str.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));

        sock.write_all(&masked_ws_frame(0x9, b"hb"))?;
        let (pong_op, pong_payload) = read_server_ws_frame(&mut sock)?;
        assert_eq!(pong_op, 0xA);
        assert_eq!(pong_payload, b"hb");

        sock.write_all(&masked_ws_frame(0x1, b"hello"))?;
        let (t_op, t_payload) = read_server_ws_frame(&mut sock)?;
        assert_eq!(t_op, 0x1);
        assert_eq!(String::from_utf8(t_payload)?, "ws:hello");

        sock.write_all(&masked_ws_frame(0x2, &[1, 2, 3, 4]))?;
        let (b_op, b_payload) = read_server_ws_frame(&mut sock)?;
        assert_eq!(b_op, 0x2);
        assert_eq!(b_payload, vec![1, 2, 3, 4]);

        let mut close_payload = 1000u16.to_be_bytes().to_vec();
        close_payload.extend_from_slice(b"done");
        sock.write_all(&masked_ws_frame(0x8, &close_payload))?;
        let (c_op, _) = read_server_ws_frame(&mut sock)?;
        assert_eq!(c_op, 0x8);
    }

    {
        let mut sock = TcpStream::connect(("127.0.0.1", port))?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        let big = vec![b'x'; 100];
        sock.write_all(
            format!(
                "POST /echo HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n",
                big.len()
            )
            .as_bytes(),
        )?;
        let _ = sock.write_all(&big);
        let (st, _, body) = read_http_response(&mut sock)?;
        assert_eq!(st, 413);
        assert_eq!(String::from_utf8(body)?, "limit=64");
    }

    {
        let mut sock = TcpStream::connect(("127.0.0.1", port))?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        sock.write_all(
            b"GET /bad-header HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )?;
        let (st, _, body) = read_http_response(&mut sock)?;
        assert_eq!(st, 500);
        assert_eq!(String::from_utf8(body)?, "rejected-header");
    }

    {
        let mut idle_conns = Vec::with_capacity(40);
        for _ in 0..40 {
            let mut s = TcpStream::connect(("127.0.0.1", port))?;
            s.set_read_timeout(Some(Duration::from_secs(5)))?;
            s.write_all(b"GET /echo?name=idle HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")?;
            let (st, _, _) = read_http_response(&mut s)?;
            assert_eq!(st, 200);
            idle_conns.push(s);
        }
        let mut probe = TcpStream::connect(("127.0.0.1", port))?;
        probe.set_read_timeout(Some(Duration::from_secs(2)))?;
        probe.write_all(
            b"GET /echo?name=fortyfirst HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )?;
        let (st, _, body) = read_http_response(&mut probe)?;
        assert_eq!(st, 200);
        assert_eq!(String::from_utf8(body)?, "GET|fortyfirst|");
        drop(idle_conns);
    }

    {
        let mut sock = TcpStream::connect(("127.0.0.1", port))?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        sock.write_all(
            b"POST /echo HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: gzip\r\nContent-Length: 4\r\n\r\nABCDGET /quit HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        )?;
        let (st, _, _) = read_http_response(&mut sock)?;
        assert_eq!(st, 400);
        let mut trailing = Vec::new();
        sock.read_to_end(&mut trailing)?;
        assert!(trailing.is_empty());
    }

    {
        let mut sock = TcpStream::connect(("127.0.0.1", port))?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        sock.write_all(b"GET /echo HTTP/1.1\r\n\r\n")?;
        let (st, _, _) = read_http_response(&mut sock)?;
        assert_eq!(st, 400);
    }

    {
        let mut sock = TcpStream::connect(("127.0.0.1", port))?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        sock.write_all(
            b"POST /upload-stream HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n28\r\n0123456789012345678901234567890123456789\r\n28\r\n0123456789012345678901234567890123456789\r\n0\r\n\r\n",
        )?;
        let (st, _, body) = read_http_response(&mut sock)?;
        assert_eq!(st, 413);
        assert_eq!(String::from_utf8(body)?, "limit=64");
    }

    {
        let mut sock = TcpStream::connect(("127.0.0.1", port))?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        sock.write_all(b"GET /quit HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")?;
        let (st, _, body) = read_http_response(&mut sock)?;
        assert_eq!(st, 200);
        assert_eq!(String::from_utf8(body)?, "bye");
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait()? {
            assert!(status.success(), "server exited non-zero: {status}");
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            return Err("server did not shut down within 5s".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn sandbox_refuses_http_server_and_flight_recorder_replays_fake_and_real_http()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = temp_dir("sandbox_and_replay")?;

    let sandbox_mo = dir.join("sandbox.mo");
    std::fs::write(
        &sandbox_mo,
        "module Sandbox\nuse HttpServer\nfn main(http: HttpServer)\n  _ = http\nend\n",
    )?;
    let sb = Command::new(mo_bin())
        .current_dir(&dir)
        .args(["run", "--sandbox", "sandbox.mo"])
        .output()?;
    assert!(!sb.status.success());
    let sb_err = String::from_utf8_lossy(&sb.stderr);
    assert!(
        sb_err.contains("HttpServer"),
        "expected sandbox stderr to mention HttpServer, got: {sb_err}"
    );

    let fake_test_mo = dir.join("fake-test.mo");
    std::fs::write(
        &fake_test_mo,
        r##"module FakeTest
use HttpServer

test "fake http record and replay"
  procs = Processes.simulated(7)
  http = HttpServer.fake()
  (port, srv) = HttpServer.start(http, procs, HttpServer.with_max_body(HttpServer.config("127.0.0.1", 0), 8), fn(ex)
    case ex.body_reader
      Error(HttpServer.BodyTooLarge(limit: lim)):
        HttpServer.respond(ex, HttpServer.text(413, "reader-limit=#{lim}")) or return Unit
      Error(_): return Unit
      Ok(reader):
        case HttpServer.read_all_chunks(reader, 2.seconds)
          Error(HttpServer.BodyTooLarge(limit: lim)):
            HttpServer.respond(ex, HttpServer.text(413, "reader-limit=#{lim}")) or return Unit
          Error(_): return Unit
          Ok(_):
            req = HttpServer.request(ex) or return Unit
            HttpServer.respond(ex, HttpServer.text(200, "hi:#{req.path}")) or return Unit
        end
    end
  end) or stop "start"
  (status, _, reader) = http.open_fake(port, "GET", "/replay-me", [], [], "".bytes, 2.seconds) or stop "open_fake"
  assert status == 200
  body = HttpServer.read_all_chunks(reader, 2.seconds) or stop "read"
  assert body.decode_utf8 == Some("hi:/replay-me")
  (status_big, _, reader_big) = http.open_fake(port, "POST", "/too-big", [], [], "0123456789".bytes, 2.seconds) or stop "open_fake_big"
  assert status_big == 413
  body_big = HttpServer.read_all_chunks(reader_big, 2.seconds) or stop "read_big"
  assert body_big.decode_utf8 == Some("reader-limit=8")
  assert HttpServer.shutdown(procs, srv, 2.seconds)
  assert status == 999
end
"##,
    )?;
    let trace_dir = dir.join("fake-traces");
    let rec_test = Command::new(mo_bin())
        .current_dir(&dir)
        .args(["test", "--record"])
        .arg(&trace_dir)
        .arg("fake-test.mo")
        .output()?;
    assert_eq!(
        rec_test.status.code(),
        Some(1),
        "mo test --record unexpected exit: {}",
        String::from_utf8_lossy(&rec_test.stderr)
    );
    let fake_trace = std::fs::read_dir(&trace_dir)?
        .next()
        .ok_or("missing fake trace file")??
        .path();
    let rep_fake = Command::new(mo_bin())
        .current_dir(&dir)
        .args(["replay", "--json"])
        .arg(&fake_trace)
        .output()?;
    assert!(
        rep_fake.status.success(),
        "mo replay fake failed: {}",
        String::from_utf8_lossy(&rep_fake.stderr)
    );
    assert!(
        String::from_utf8_lossy(&rep_fake.stdout).contains("\"verdict\": \"reproduced\"")
            || String::from_utf8_lossy(&rep_fake.stdout).contains("\"verdict\":\"reproduced\"")
    );
    let rew_fake = Command::new(mo_bin())
        .current_dir(&dir)
        .arg("rewind")
        .arg(&fake_trace)
        .arg("--json")
        .output()?;
    assert!(
        rew_fake.status.success(),
        "mo rewind fake failed: {}",
        String::from_utf8_lossy(&rew_fake.stderr)
    );
    assert!(String::from_utf8_lossy(&rew_fake.stdout).contains("\"kind\":\"test-failure\""));

    let real_mo = dir.join("real-rec.mo");
    std::fs::write(
        &real_mo,
        r##"module RealRec
use HttpServer

fn handle_one(ex: HttpServer.Exchange) : Unit
  reader = ex.body_reader or return Unit
  case HttpServer.read_all_chunks(reader, 2.seconds)
    Error(HttpServer.BodyTooLarge(limit: lim)):
      HttpServer.respond(ex, HttpServer.text(413, "real-limit=#{lim}")) or return Unit
    Error(_): return Unit
    Ok(_):
      req = HttpServer.request(ex) or return Unit
      HttpServer.respond(ex, HttpServer.text(200, "real:#{req.path}")) or return Unit
  end
end

fn main(console: Console, clock: Clock, http: HttpServer, procs: Processes)
  cfg = HttpServer.with_max_body(HttpServer.config("127.0.0.1", 0), 16)
  listener = HttpServer.listen(http, cfg) or stop "listen"
  port = listener.port
  console.print("PORT=#{port}")
  console.flush
  case listener.accept_spawn(procs, 20.milliseconds, fn(_ex)
    Unit
  end)
    Error(HttpServer.TimedOut): Unit
    else: stop "expected TimedOut"
  end
  c1 = listener.accept_spawn(procs, 5.seconds, handle_one) or stop "accept1"
  while procs.alive?(c1)
    clock.sleep(5.milliseconds)
  end
  c2 = listener.accept_spawn(procs, 5.seconds, handle_one) or stop "accept2"
  while procs.alive?(c2)
    clock.sleep(5.milliseconds)
  end
  listener.close
end
"##,
    )?;
    let mut rec_real = Command::new(mo_bin())
        .current_dir(&dir)
        .args(["run", "--record", "real.motrace", "real-rec.mo"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut rec_stdout = BufReader::new(rec_real.stdout.take().ok_or("stdout")?);
    let real_port = wait_for_port(&mut rec_real, &mut rec_stdout)?;
    std::thread::sleep(Duration::from_millis(50));
    {
        let mut sock = TcpStream::connect(("127.0.0.1", real_port))?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        sock.write_all(
            b"POST /big-stream HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n14\r\n01234567890123456789\r\n0\r\n\r\n",
        )?;
        let (st, _, body) = read_http_response(&mut sock)?;
        assert_eq!(st, 413);
        assert_eq!(String::from_utf8(body)?, "real-limit=16");
    }
    {
        let mut sock = TcpStream::connect(("127.0.0.1", real_port))?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        sock.write_all(
            b"GET /live-trace HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )?;
        let (st, _, body) = read_http_response(&mut sock)?;
        assert_eq!(st, 200);
        assert_eq!(String::from_utf8(body)?, "real:/live-trace");
    }
    let rec_status = rec_real.wait()?;
    assert!(rec_status.success());

    let rep_real = Command::new(mo_bin())
        .current_dir(&dir)
        .args(["replay", "--json", "real.motrace"])
        .output()?;
    assert!(
        rep_real.status.success(),
        "mo replay real failed: {}",
        String::from_utf8_lossy(&rep_real.stderr)
    );
    assert!(
        String::from_utf8_lossy(&rep_real.stdout).contains("\"verdict\": \"reproduced\"")
            || String::from_utf8_lossy(&rep_real.stdout).contains("\"verdict\":\"reproduced\"")
    );

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn real_loopback_tls_from_pem_bytes_serves_https() -> Result<(), Box<dyn std::error::Error>> {
    let dir = temp_dir("tls")?;
    let cert =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])?;
    let cert_pem = cert.cert.pem();
    let key_pem = cert.signing_key.serialize_pem();
    std::fs::write(dir.join("cert.pem"), &cert_pem)?;
    std::fs::write(dir.join("key.pem"), &key_pem)?;

    let main_mo = dir.join("main.mo");
    let source = r##"module Main
use HttpServer

fn ignore_res[T, E](res: Result(T, E)) : Unit
  case res
    Ok(_): Unit
    Error(_): Unit
  end
end

fn main(console: Console, files: ReadFiles, http: HttpServer, procs: Processes)
  cert = files.read_bytes("cert.pem") or stop "cert"
  key = files.read_bytes("key.pem") or stop "key"
  (done_pid, done_box) = Processes.open_mailbox[Unit](procs, 1) or stop "open"
  cfg = HttpServer.with_tls(HttpServer.config("127.0.0.1", 0), cert, key)
  (port, srv) = HttpServer.start(http, procs, cfg, fn(ex)
    case HttpServer.request(ex)
      Error(_): Unit
      Ok(req):
        ignore_res(HttpServer.respond(ex, HttpServer.text(200, "tls:#{req.path}")))
        ignore_res(done_pid.send(Unit))
    end
  end) or stop "tls start failed"
  console.print("PORT=#{port}")
  console.flush
  ignore_res(done_box.receive(10.seconds))
  done_box.close
  if not HttpServer.shutdown(procs, srv, 5.seconds)
    stop "tls shutdown failed"
  end
end
"##;
    std::fs::write(&main_mo, source)?;

    let mut child = Command::new(mo_bin())
        .current_dir(&dir)
        .args(["run", "main.mo"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut child_stdout = BufReader::new(child.stdout.take().ok_or("stdout")?);
    let port = wait_for_port(&mut child, &mut child_stdout)?;

    {
        let eof_probe = TcpStream::connect(("127.0.0.1", port))?;
        drop(eof_probe);
        let mut plain_probe = TcpStream::connect(("127.0.0.1", port))?;
        let _ = plain_probe.write_all(b"GET /plain HTTP/1.1\r\nHost: localhost\r\n\r\n");
        drop(plain_probe);
    }

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let client_cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCert))
        .with_no_client_auth();

    let server_name = ServerName::try_from("localhost".to_string())?;
    let conn = ClientConnection::new(Arc::new(client_cfg), server_name)?;
    let sock = TcpStream::connect(("127.0.0.1", port))?;
    sock.set_read_timeout(Some(Duration::from_secs(5)))?;
    sock.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut tls = StreamOwned::new(conn, sock);
    tls.write_all(b"GET /secure-ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    tls.flush()?;

    let (st, _, body) = read_http_response(&mut tls)?;
    assert_eq!(st, 200);
    assert_eq!(String::from_utf8(body)?, "tls:/secure-ping");

    let status = child.wait()?;
    assert!(status.success(), "tls server exited non-zero: {status}");

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn slowloris_64_tcp_and_tls_clients_do_not_starve_http_or_sqlite()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = temp_dir("slowloris_64")?;
    let cert =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])?;
    std::fs::write(dir.join("cert.pem"), cert.cert.pem())?;
    std::fs::write(dir.join("key.pem"), cert.signing_key.serialize_pem())?;

    let source = r##"module Main
use HttpServer

fn ignore_res[T, E](res: Result(T, E)) : Unit
  case res
    Ok(_): Unit
    Error(_): Unit
  end
end

fn handle_exchange(ex: HttpServer.Exchange, sql: Sqlite, done_pid: Pid(Unit)) : Unit
  case HttpServer.request(ex)
    Error(_): return Unit
    Ok(req):
      case req.path
        "/db":
          db = sql.open("bench.sqlite") or stop "open db"
          ignore_res(db.run("INSERT INTO hits (v) VALUES (1)", []))
          rows = db.query("SELECT id FROM hits", []) or stop "query db"
          ignore_res(HttpServer.respond(ex, HttpServer.text(200, "rows=#{rows.rows.size}")))
        "/quit":
          ignore_res(HttpServer.respond(ex, HttpServer.text(200, "bye")))
          ignore_res(done_pid.send(Unit))
        else:
          ignore_res(HttpServer.respond(ex, HttpServer.text(404, "missing")))
      end
  end
end

fn main(console: Console, files: ReadFiles, sql: Sqlite, http: HttpServer, procs: Processes)
  db = sql.open("bench.sqlite") or stop "init open"
  ignore_res(db.run("CREATE TABLE IF NOT EXISTS hits (id INTEGER PRIMARY KEY AUTOINCREMENT, v INTEGER)", []))
  cert = files.read_bytes("cert.pem") or stop "cert"
  key = files.read_bytes("key.pem") or stop "key"
  (done_pid, done_box) = Processes.open_mailbox[Unit](procs, 2) or stop "open"

  http_cfg = HttpServer.with_idle_timeout(HttpServer.config("127.0.0.1", 0), 2.seconds)
  (http_port, http_srv) = HttpServer.start(http, procs, http_cfg, fn(ex)
    handle_exchange(ex, sql, done_pid)
  end) or stop "http start"

  tls_cfg = HttpServer.with_tls(
    HttpServer.with_idle_timeout(HttpServer.config("127.0.0.1", 0), 2.seconds),
    cert,
    key
  )
  (tls_port, tls_srv) = HttpServer.start(http, procs, tls_cfg, fn(ex)
    handle_exchange(ex, sql, done_pid)
  end) or stop "tls start"

  console.print("PORTS=#{http_port},#{tls_port}")
  console.flush
  ignore_res(done_box.receive(15.seconds))
  done_box.close
  if not HttpServer.shutdown(procs, http_srv, 5.seconds)
    stop "http shutdown"
  end
  if not HttpServer.shutdown(procs, tls_srv, 5.seconds)
    stop "tls shutdown"
  end
end
"##;
    std::fs::write(dir.join("main.mo"), source)?;

    let mut child = Command::new(mo_bin())
        .current_dir(&dir)
        .args(["run", "main.mo"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut child_stdout = BufReader::new(child.stdout.take().ok_or("stdout")?);
    let mut line = String::new();
    let n = child_stdout.read_line(&mut line)?;
    assert!(n > 0, "server exited before printing ports");
    let ports_str = line
        .trim()
        .strip_prefix("PORTS=")
        .ok_or_else(|| format!("unexpected ports line: {line}"))?;
    let (http_s, tls_s) = ports_str.split_once(',').ok_or("missing comma")?;
    let http_port: u16 = http_s.parse()?;
    let tls_port: u16 = tls_s.parse()?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls_client_cfg = Arc::new(
        ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyCert))
            .with_no_client_auth(),
    );

    let mut slow_handles = Vec::new();
    let started_slow = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let alive_slow = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for _ in 0..32 {
        let started = Arc::clone(&started_slow);
        let alive = Arc::clone(&alive_slow);
        slow_handles.push(std::thread::spawn(move || -> bool {
            let Ok(mut sock) = TcpStream::connect(("127.0.0.1", http_port)) else {
                return false;
            };
            let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
            let _ = sock.set_write_timeout(Some(Duration::from_secs(2)));
            if sock.write_all(b"G").is_err() {
                return false;
            }
            alive.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            started.fetch_add(1, std::sync::atomic::Ordering::Release);
            let t0 = Instant::now();
            let mut probe = [0u8; 16];
            let mut severed = false;
            while t0.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(80));
                if sock.write_all(b"X").is_err() {
                    severed = true;
                    break;
                }
                if let Ok(0) = sock.read(&mut probe) {
                    severed = true;
                    break;
                }
            }
            alive.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            severed
        }));
    }
    for _ in 0..40 {
        let cfg = Arc::clone(&tls_client_cfg);
        let started = Arc::clone(&started_slow);
        let alive = Arc::clone(&alive_slow);
        slow_handles.push(std::thread::spawn(move || -> bool {
            let Ok(sock) = TcpStream::connect(("127.0.0.1", tls_port)) else {
                return false;
            };
            let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
            let _ = sock.set_write_timeout(Some(Duration::from_secs(3)));
            let Ok(server_name) = ServerName::try_from("localhost".to_string()) else {
                return false;
            };
            let Ok(conn) = ClientConnection::new(cfg, server_name) else {
                return false;
            };
            let mut tls = StreamOwned::new(conn, sock);
            if tls.write_all(b"G").is_err() || tls.flush().is_err() {
                return false;
            }
            alive.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            started.fetch_add(1, std::sync::atomic::Ordering::Release);
            let _ = tls.sock.set_read_timeout(Some(Duration::from_millis(50)));
            let t0 = Instant::now();
            let mut probe = [0u8; 16];
            let mut severed = false;
            while t0.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(80));
                if tls.write_all(b"X").is_err() || tls.flush().is_err() {
                    severed = true;
                    break;
                }
                if let Ok(0) = tls.read(&mut probe) {
                    severed = true;
                    break;
                }
            }
            alive.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            severed
        }));
    }

    let wait_start = Instant::now();
    while started_slow.load(std::sync::atomic::Ordering::Acquire) < 72 {
        assert!(
            wait_start.elapsed() < Duration::from_millis(1200),
            "72 slowloris clients (32 TCP + 40 TLS) failed to establish concurrently before timeout (got {} in {:?})",
            started_slow.load(std::sync::atomic::Ordering::Acquire),
            wait_start.elapsed()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        alive_slow.load(std::sync::atomic::Ordering::Acquire),
        72,
        "all 72 slowloris clients must be simultaneously alive while probing /db"
    );

    let mut max_req_ms = 0u128;
    for i in 1..=16usize {
        let t0 = Instant::now();
        let mut sock = TcpStream::connect(("127.0.0.1", http_port))?;
        sock.set_read_timeout(Some(Duration::from_secs(2)))?;
        sock.set_write_timeout(Some(Duration::from_secs(2)))?;
        sock.write_all(b"GET /db HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")?;
        let (st, _, body) = read_http_response(&mut sock)?;
        let elapsed_ms = t0.elapsed().as_millis();
        max_req_ms = max_req_ms.max(elapsed_ms);
        assert_eq!(st, 200);
        assert_eq!(String::from_utf8(body)?, format!("rows={i}"));
        assert!(
            elapsed_ms < 200,
            "HTTP+SQLite request #{i} starved under 64 Slowloris clients: {elapsed_ms}ms"
        );
    }

    for (idx, h) in slow_handles.into_iter().enumerate() {
        let severed = h.join().map_err(|_| "slowloris thread panicked")?;
        assert!(severed, "Slowloris client #{idx} was not timed out cleanly");
    }

    {
        let mut sock = TcpStream::connect(("127.0.0.1", http_port))?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        sock.write_all(b"GET /quit HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")?;
        let (st, _, body) = read_http_response(&mut sock)?;
        assert_eq!(st, 200);
        assert_eq!(String::from_utf8(body)?, "bye");
    }

    let status = child.wait()?;
    assert!(
        status.success(),
        "slowloris server exited non-zero: {status} (max_req_ms={max_req_ms})"
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn slow_reader_trickling_response_hits_total_monotonic_write_deadline()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = temp_dir("slow_reader")?;
    let source = r##"module Main
use HttpServer

fn ignore_res[T, E](res: Result(T, E)) : Unit
  case res
    Ok(_): Unit
    Error(_): Unit
  end
end

fn repeat_16(doublings: Int) : Bytes
  var s = "0123456789abcdef"
  var i = 0
  while i < doublings
    s = "#{s}#{s}"
    i = i + 1
  end
  s.bytes
end

fn main(console: Console, http: HttpServer, procs: Processes)
  big_body = repeat_16(19)
  chunk_64k = repeat_16(12)
  (done_pid, done_box) = Processes.open_mailbox[Unit](procs, 2) or stop "open"
  (report_pid, report_box) = Processes.open_mailbox[Text](procs, 8) or stop "report"
  cfg = HttpServer.with_idle_timeout(HttpServer.config("127.0.0.1", 0), 500.milliseconds)

  (port, srv) = HttpServer.start(http, procs, cfg, fn(ex)
    case HttpServer.request(ex)
      Error(_): return Unit
      Ok(req):
        case req.path
          "/big":
            case HttpServer.respond(ex, HttpServer.response(200, [("content-type", "application/octet-stream")], big_body))
              Error(HttpServer.TimedOut): ignore_res(report_pid.send("BIG_TIMED_OUT"))
              Error(HttpServer.ConnectionClosed): ignore_res(report_pid.send("BIG_CLOSED"))
              Ok(_): ignore_res(report_pid.send("BIG_OK"))
              Error(_): ignore_res(report_pid.send("BIG_OTHER"))
            end
          "/stream-slow":
            case ex.start_stream(200, [("content-type", "application/octet-stream")])
              Error(_): ignore_res(report_pid.send("STREAM_START_ERR"))
              Ok(writer):
                var i = 0
                while i < 256
                  case writer.write_chunk(chunk_64k)
                    Ok(_): i = i + 1
                    Error(HttpServer.TimedOut):
                      ignore_res(report_pid.send("STREAM_TIMED_OUT"))
                      return Unit
                    Error(_):
                      ignore_res(report_pid.send("STREAM_OTHER_ERR"))
                      return Unit
                  end
                end
                ignore_res(writer.finish)
                ignore_res(report_pid.send("STREAM_OK"))
            end
          "/fast":
            ignore_res(HttpServer.respond(ex, HttpServer.text(200, "fast-ok")))
          "/quit":
            ignore_res(HttpServer.respond(ex, HttpServer.text(200, "bye")))
            ignore_res(done_pid.send(Unit))
          else:
            ignore_res(HttpServer.respond(ex, HttpServer.text(404, "missing")))
        end
    end
  end) or stop "start"

  console.print("PORT=#{port}")
  console.flush

  first_report = case report_box.receive(5.seconds)
    Ok(s): s
    Error(_): "MISSING_1"
  end
  console.print("REPORT1=#{first_report}")
  console.flush

  second_report = case report_box.receive(5.seconds)
    Ok(s): s
    Error(_): "MISSING_2"
  end
  console.print("REPORT2=#{second_report}")
  console.flush

  ignore_res(done_box.receive(10.seconds))
  done_box.close
  report_box.close
  if not HttpServer.shutdown(procs, srv, 5.seconds)
    stop "shutdown"
  end
end
"##;
    std::fs::write(dir.join("main.mo"), source)?;

    let mut child = Command::new(mo_bin())
        .current_dir(&dir)
        .args(["run", "main.mo"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut child_stdout = BufReader::new(child.stdout.take().ok_or("stdout")?);
    let port = wait_for_port(&mut child, &mut child_stdout)?;

    let t_big = Instant::now();
    let trickle_big = std::thread::spawn(move || -> io::Result<()> {
        let mut sock = TcpStream::connect(("127.0.0.1", port))?;
        sock.set_read_timeout(Some(Duration::from_millis(50)))?;
        sock.write_all(b"GET /big HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")?;
        let mut one = [0u8; 1];
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(40));
            match sock.read(&mut one) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
        Ok(())
    });

    std::thread::sleep(Duration::from_millis(120));
    let t_fast = Instant::now();
    {
        let mut fast = TcpStream::connect(("127.0.0.1", port))?;
        fast.set_read_timeout(Some(Duration::from_secs(2)))?;
        fast.write_all(b"GET /fast HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")?;
        let (st, _, body) = read_http_response(&mut fast)?;
        assert_eq!(st, 200);
        assert_eq!(String::from_utf8(body)?, "fast-ok");
    }
    assert!(
        t_fast.elapsed() < Duration::from_millis(200),
        "sibling /fast request stalled while slow reader trickled: {:?}",
        t_fast.elapsed()
    );

    let mut rep1 = String::new();
    child_stdout.read_line(&mut rep1)?;
    let big_elapsed = t_big.elapsed();
    assert_eq!(rep1.trim(), "REPORT1=BIG_TIMED_OUT");
    assert!(
        big_elapsed >= Duration::from_millis(400) && big_elapsed < Duration::from_millis(1800),
        "expected /big total monotonic write deadline ~500ms, got {big_elapsed:?}"
    );
    let _ = trickle_big.join();

    let t_stream = Instant::now();
    let trickle_stream = std::thread::spawn(move || -> io::Result<()> {
        let mut sock = TcpStream::connect(("127.0.0.1", port))?;
        sock.set_read_timeout(Some(Duration::from_millis(50)))?;
        sock.write_all(
            b"GET /stream-slow HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )?;
        let mut one = [0u8; 1];
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(40));
            match sock.read(&mut one) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
        Ok(())
    });
    let mut rep2 = String::new();
    child_stdout.read_line(&mut rep2)?;
    let stream_elapsed = t_stream.elapsed();
    assert_eq!(rep2.trim(), "REPORT2=STREAM_TIMED_OUT");
    assert!(
        stream_elapsed < Duration::from_millis(2000),
        "expected /stream-slow chunk write deadline ~500ms, got {stream_elapsed:?}"
    );
    let _ = trickle_stream.join();

    let mut stalled_on_shutdown = TcpStream::connect(("127.0.0.1", port))?;
    stalled_on_shutdown
        .write_all(b"GET /big HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")?;
    std::thread::sleep(Duration::from_millis(80));

    let t_quit = Instant::now();
    {
        let mut quit = TcpStream::connect(("127.0.0.1", port))?;
        quit.set_read_timeout(Some(Duration::from_secs(2)))?;
        quit.write_all(b"GET /quit HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")?;
        let (st, _, body) = read_http_response(&mut quit)?;
        assert_eq!(st, 200);
        assert_eq!(String::from_utf8(body)?, "bye");
    }
    let status = child.wait()?;
    assert!(status.success(), "slow_reader server exited: {status}");
    assert!(
        t_quit.elapsed() < Duration::from_millis(1500),
        "shutdown did not cancel stalled writer promptly: {:?}",
        t_quit.elapsed()
    );
    drop(stalled_on_shutdown);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
