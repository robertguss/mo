module HttpServer
expose Config(..),
TlsConfig(..),
Request(..),
Response(..),
SseEvent(..),
ServerCmd(..),
config,
with_tls,
with_max_body,
with_idle_timeout,
listen,
request,
respond,
send,
serve,
start,
shutdown,
read_all_chunks,
response,
text,
bytes,
html,
json_status,
redirect,
no_content,
with_header,
header,
headers_named,
query_param,
body_text
use Json
use Process

struct TlsConfig
  cert_pem: Bytes
  key_pem: Bytes
end

struct Config
  host: Text
  port: Int
  tls: Option(TlsConfig)
  max_body_bytes: Int
  idle_timeout: Duration
end

struct Request
  method: Text
  path: Text
  query: List((Text, Text))
  headers: List((Text, Text))
  body: Bytes
  peer: Text
end

struct Response
  status: Int
  headers: List((Text, Text))
  body: Bytes
end

struct SseEvent
  event: Option(Text)
  id: Option(Text)
  data: Text
end

enum ServerCmd
  Shutdown(Pid(Unit))
end

fn config(host: Text, port: Int) : Config
  Config(host: host, port: port, tls: None, max_body_bytes: 16777216, idle_timeout: 30.seconds)
end

fn with_tls(cfg: Config, cert_pem: Bytes, key_pem: Bytes) : Config
  var changed = cfg
  changed.tls = Some(TlsConfig(cert_pem: cert_pem, key_pem: key_pem))
  changed
end

fn with_max_body(cfg: Config, max_body_bytes: Int) : Config
  var changed = cfg
  changed.max_body_bytes = max_body_bytes
  changed
end

fn with_idle_timeout(cfg: Config, idle_timeout: Duration) : Config
  var changed = cfg
  changed.idle_timeout = idle_timeout
  changed
end

fn listen(http: HttpServer, cfg: Config) : Result(HttpServer.Listener, HttpServer.ServerError)
  tls_pair = case cfg.tls
    None: None
    Some(t): Some((t.cert_pem, t.key_pem))
  end
  http.bind(cfg.host, cfg.port, tls_pair, cfg.max_body_bytes, cfg.idle_timeout)
end

fn request(exchange: HttpServer.Exchange) : Result(Request, HttpServer.ServerError)
  case exchange.read_request
    Error(err): Error(err)
    Ok((method, path, query, headers, body, peer)): Ok(
      Request(method: method, path: path, query: query, headers: headers, body: body, peer: peer)
    )
  end
end

fn respond(exchange: HttpServer.Exchange, resp: Response) : Result(Unit, HttpServer.ServerError)
  exchange.write_response(resp.status, resp.headers, resp.body)
end

fn send(stream: HttpServer.SseStream, ev: SseEvent) : Result(Unit, HttpServer.ServerError)
  stream.write_event(ev.event, ev.id, ev.data)
end

fn serve(
  listener: HttpServer.Listener,
  processes: Processes,
  handler: fn(HttpServer.Exchange) : Unit
) : Result(Unit, HttpServer.ServerError)
  while true
    case listener.accept_spawn(processes, 50.milliseconds, handler)
      Ok(_): Unit
      Error(HttpServer.TimedOut): Unit
      Error(HttpServer.TooManyConnections): Unit
      Error(HttpServer.ConnectionClosed): return Ok(Unit)
      Error(err): return Error(err)
    end
  end
  Ok(Unit)
end

fn ignore_send[T](res: Result(Unit, T)) : Unit
  case res
    Ok(_): Unit
    Error(_): Unit
  end
end

fn accept_loop_worker(
  http: HttpServer,
  processes: Processes,
  cfg: Config,
  ready: Pid(Result(Int, HttpServer.ServerError)),
  cmd_inbox: Mailbox(ServerCmd),
  handler: fn(HttpServer.Exchange) : Unit
) : Unit
  case listen(http, cfg)
    Error(err):
      ignore_send(ready.send(Error(err)))
      Unit
    Ok(listener):
      ignore_send(ready.send(Ok(listener.port)))
      while true
        case cmd_inbox.receive(0.milliseconds)
          Ok(Shutdown(ack)):
            listener.close
            ignore_send(ack.send(Unit))
            return Unit
          Error(Process.Closed):
            listener.close
            return Unit
          Error(Process.TimedOut): Unit
        end
        case listener.accept_spawn(processes, 20.milliseconds, handler)
          Ok(_): Unit
          Error(HttpServer.TimedOut): Unit
          Error(HttpServer.TooManyConnections): Unit
          Error(_):
            listener.close
            return Unit
        end
      end
      Unit
  end
end

fn start(
  http: HttpServer,
  processes: Processes,
  cfg: Config,
  handler: fn(HttpServer.Exchange) : Unit
) : Result((Int, Pid(ServerCmd)), HttpServer.ServerError)
  case Process.with_mailbox[
    Result(Int, HttpServer.ServerError),
    Result((Int, Pid(ServerCmd)), HttpServer.ServerError)
  ](
    processes,
    1,
    fn(ready_pid, ready_inbox)
      case Process.spawn[ServerCmd](
        processes,
        fn(cmd_inbox)
          accept_loop_worker(http, processes, cfg, ready_pid, cmd_inbox, handler)
        end
      )
        Error(_): Error(HttpServer.TooManyConnections)
        Ok(cmd_pid):
          case ready_inbox.receive(30.seconds)
            Ok(Ok(port)): Ok((port, cmd_pid))
            Ok(Error(err)): Error(err)
            Error(Process.TimedOut): Error(HttpServer.TimedOut)
            Error(Process.Closed): Error(HttpServer.ConnectionClosed)
          end
      end
    end
  )
    Ok(result): result
    Error(_): Error(HttpServer.TooManyConnections)
  end
end

fn shutdown(processes: Processes, server: Pid(ServerCmd), timeout: Duration) : Bool
  case Process.ask[ServerCmd, Unit](processes, server, timeout, fn(reply) Shutdown(reply) end)
    Ok(Unit): true
    Error(_): false
  end
end

fn read_all_chunks(reader: HttpServer.BodyReader, timeout: Duration) : Result(
  Bytes,
  HttpServer.ServerError
)
  var parts = []
  while true
    case reader.next_chunk(65536, timeout)
      Error(err): return Error(err)
      Ok(None): return Ok(Bytes.join(parts))
      Ok(Some(chunk)): parts = parts.append(chunk)
    end
  end
  Ok(Bytes.join(parts))
end

fn response(status: Int, headers: List((Text, Text)), body: Bytes) : Response
  Response(status: status, headers: headers, body: body)
end

fn text(status: Int, body: Text) : Response
  Response(
    status: status,
    headers: [("content-type", "text/plain; charset=utf-8")],
    body: body.bytes
  )
end

fn html(status: Int, body: Text) : Response
  Response(
    status: status,
    headers: [("content-type", "text/html; charset=utf-8")],
    body: body.bytes
  )
end

fn bytes(status: Int, content_type: Text, body: Bytes) : Response
  Response(status: status, headers: [("content-type", content_type)], body: body)
end

fn json_status[T](status: Int, value: T) : Response where T: Json
  Response(
    status: status,
    headers: [("content-type", "application/json; charset=utf-8")],
    body: Json.encode(value).bytes
  )
end

fn redirect(status: Int, location: Text) : Response
  Response(status: status, headers: [("location", location)], body: "".bytes)
end

fn no_content() : Response
  Response(status: 204, headers: [], body: "".bytes)
end

fn with_header(resp: Response, name: Text, value: Text) : Response
  var changed = resp
  lowered = name.ascii_lowercase
  kept = resp.headers.filter(fn(h) h.0.ascii_lowercase != lowered end)
  changed.headers = kept.append((name, value))
  changed
end

fn header(req: Request, name: Text) : Option(Text)
  lowered = name.ascii_lowercase
  req.headers.find(fn(h) h.0.ascii_lowercase == lowered end).map(fn(h) h.1 end)
end

fn headers_named(req: Request, name: Text) : List(Text)
  lowered = name.ascii_lowercase
  req.headers.filter(fn(h) h.0.ascii_lowercase == lowered end).map(fn(h) h.1 end)
end

fn query_param(req: Request, name: Text) : Option(Text)
  req.query.find(fn(q) q.0 == name end).map(fn(q) q.1 end)
end

fn body_text(req: Request) : Option(Text)
  req.body.decode_utf8
end

test "HttpServer.fake serves requests, checks allow_bind, enforces max body and already responded"
  procs = Processes.simulated(7)
  http = HttpServer.fake()
  restricted = http.allow_bind("127.0.0.1", 0)
  assert listen(restricted, config("0.0.0.0", 8080)) is
    Error(HttpServer.BindDenied(host: "0.0.0.0", port: 8080))
  bad_tls = with_tls(config("127.0.0.1", 0), "not pem".bytes, "not key".bytes)
  assert listen(restricted, bad_tls) is Error(HttpServer.InvalidTls(reason: _))

  cfg = with_max_body(config("127.0.0.1", 0), 8)
  (port, srv) = start(
    restricted,
    procs,
    cfg,
    fn(ex)
      case request(ex)
        Error(HttpServer.BodyTooLarge(limit: _)): ignore_send(respond(ex, text(413, "too large")))
        Error(_): Unit
        Ok(req):
          tag = header(req, "X-Tag") or "none"
          q = query_param(req, "who") or "world"
          body_s = body_text(req) or ""
          first = respond(ex, text(200, "#{req.method} #{req.path} #{q} #{tag} #{body_s}"))
          assert first == Ok(Unit)
          second = respond(ex, text(200, "dup"))
          assert second == Error(HttpServer.AlreadyResponded)
      end
    end
  ) or
    stop "start failed"

  (status, hdrs, reader) = http.open_fake(
    port,
    "POST",
    "/greet",
    [("who", "mo")],
    [("x-tag", "v1")],
    "hi".bytes,
    5.seconds
  ) or
    stop "open_fake failed"
  assert status == 200
  assert hdrs.find(fn(h) h.0.ascii_lowercase == "content-type" end).map(fn(h) h.1 end) ==
    Some("text/plain; charset=utf-8")
  body = read_all_chunks(reader, 5.seconds) or stop "read failed"
  assert body.decode_utf8 == Some("POST /greet mo v1 hi")

  (status2, _, reader2) = http.open_fake(port, "POST", "/big", [], [], "123456789".bytes, 5.seconds) or
    stop "open_fake big failed"
  assert status2 == 413
  body2 = read_all_chunks(reader2, 5.seconds) or stop "read big failed"
  assert body2.decode_utf8 == Some("too large")

  assert shutdown(procs, srv, 5.seconds)
end

test "HttpServer.fake streams chunks, SSE events with CRLF escaping, and WebSockets deterministically"
  procs = Processes.simulated(42)
  http = HttpServer.fake()
  (port, srv) = start(
    http,
    procs,
    config("127.0.0.1", 0),
    fn(ex)
      case request(ex)
        Error(_): Unit
        Ok(req):
          case req.path
            "/stream":
              case ex.start_stream(200, [("x-mode", "chunked")])
                Error(_): Unit
                Ok(writer):
                  ignore_send(writer.write_chunk("alpha-".bytes))
                  ignore_send(writer.write_chunk("beta".bytes))
                  ignore_send(writer.finish)
              end
            "/sse":
              case ex.start_sse([])
                Error(_): Unit
                Ok(sse):
                  ignore_send(
                    send(
                      sse,
                      SseEvent(
                        event: Some("note\r\ninjected"),
                        id: Some("1\n2"),
                        data: "line1\nline2"
                      )
                    )
                  )
                  ignore_send(sse.ping)
                  sse.close
              end
            "/ws":
              case ex.upgrade_ws
                Error(_): Unit
                Ok(ws):
                  while true
                    case ws.receive(5.seconds)
                      Ok(HttpServer.WsText(msg)): ignore_send(ws.send_text("echo:#{msg}"))
                      Ok(HttpServer.WsBytes(raw)): ignore_send(ws.send_bytes(raw))
                      Ok(HttpServer.WsClosed(code: _, reason: _)): return Unit
                      Error(_): return Unit
                    end
                  end
              end
            else: ignore_send(respond(ex, text(404, "missing")))
          end
      end
    end
  ) or
    stop "start failed"

  (st, _, stream_reader) = http.open_fake(port, "GET", "/stream", [], [], "".bytes, 5.seconds) or
    stop "stream open"
  assert st == 200
  streamed = read_all_chunks(stream_reader, 5.seconds) or stop "stream read"
  assert streamed.decode_utf8 == Some("alpha-beta")

  (sse_st, sse_hdrs, sse_reader) = http.open_fake(port, "GET", "/sse", [], [], "".bytes, 5.seconds) or
    stop "sse open"
  assert sse_st == 200
  assert sse_hdrs.find(fn(h) h.0.ascii_lowercase == "content-type" end).map(fn(h) h.1 end) ==
    Some("text/event-stream")
  sse_raw = read_all_chunks(sse_reader, 5.seconds) or stop "sse read"
  assert sse_raw.decode_utf8 ==
    Some("event: noteinjected\nid: 12\ndata: line1\ndata: line2\n\n: ping\n\n")

  ws = http.open_fake_ws(port, "GET", "/ws", [], [], "".bytes, 5.seconds) or stop "ws open"
  assert ws.send_text("hello") == Ok(Unit)
  assert ws.receive(5.seconds) == Ok(HttpServer.WsText("echo:hello"))
  assert ws.send_bytes("bin".bytes) == Ok(Unit)
  assert ws.receive(5.seconds) == Ok(HttpServer.WsBytes("bin".bytes))
  assert ws.close(1000, "bye") == Ok(Unit)

  assert shutdown(procs, srv, 5.seconds)
end
