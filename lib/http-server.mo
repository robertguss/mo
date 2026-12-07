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
make_request,
get,
post,
put,
patch,
delete,
with_bearer,
with_query,
with_json,
with_text,
with_bytes,
bearer_token,
percent_decode,
parse_query_string,
response,
text,
bytes,
html,
json_status,
encoded_json_response,
redirect,
redirect_see_other,
no_content,
sse_response,
with_header,
add_header,
header,
headers_named,
query_param,
body_text,
body_json,
ok?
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
  while not Process.code_upgraded?(processes)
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
      while not Process.code_upgraded?(processes)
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

fn hex_nibble(b: Int) : Option(Int)
  if b >= 48 and b <= 57
    Some(b - 48)
  else if b >= 65 and b <= 70
    Some(b - 55)
  else if b >= 97 and b <= 102
    Some(b - 87)
  else
    None
  end
end

fn percent_decode(raw: Text, plus_space?: Bool) : Option(Text)
  src = raw.bytes
  n = src.size
  var decoded = []
  var i = 0
  while i < n
    b = (try src.get(i)).to_int
    if b == 37
      return None if i + 2 >= n
      hi = try hex_nibble((try src.get(i + 1)).to_int)
      lo = try hex_nibble((try src.get(i + 2)).to_int)
      decoded = decoded.append(hi * 16 + lo)
      i += 3
    else if plus_space? and b == 43
      decoded = decoded.append(32)
      i += 1
    else
      decoded = decoded.append(b)
      i += 1
    end
  end
  m = decoded.size
  var chars = []
  var at = 0
  while at < m
    b0 = try decoded.get(at)
    if b0 < 128
      chars = chars.append(try b0.to_char)
      at += 1
    else if b0 >= 194 and b0 <= 223
      return None if at + 1 >= m
      b1 = try decoded.get(at + 1)
      return None if b1 < 128 or b1 > 191
      cp = (b0 - 192) * 64 + (b1 - 128)
      chars = chars.append(try cp.to_char)
      at += 2
    else if b0 >= 224 and b0 <= 239
      return None if at + 2 >= m
      b1 = try decoded.get(at + 1)
      b2 = try decoded.get(at + 2)
      return None if b1 < 128 or b1 > 191 or b2 < 128 or b2 > 191
      cp = (b0 - 224) * 4096 + (b1 - 128) * 64 + (b2 - 128)
      return None if cp < 2048
      chars = chars.append(try cp.to_char)
      at += 3
    else if b0 >= 240 and b0 <= 244
      return None if at + 3 >= m
      b1 = try decoded.get(at + 1)
      b2 = try decoded.get(at + 2)
      b3 = try decoded.get(at + 3)
      return None if b1 < 128 or b1 > 191 or b2 < 128 or b2 > 191 or b3 < 128 or b3 > 191
      cp = (b0 - 240) * 262144 + (b1 - 128) * 4096 + (b2 - 128) * 64 + (b3 - 128)
      return None if cp < 65536
      chars = chars.append(try cp.to_char)
      at += 4
    else
      return None
    end
  end
  Some(Text.from_chars(chars))
end

fn parse_query_string(raw: Text) : List((Text, Text))
  return [] if raw.empty?
  var out = []
  for part in raw.split("&")
    continue if part.empty?
    pieces = part.split("=")
    k_raw = pieces.first or ""
    v_raw = if pieces.size > 1: pieces.drop(1).join("=") else: ""
    k = percent_decode(k_raw, true) or k_raw
    v = percent_decode(v_raw, true) or v_raw
    out = out.append((k, v))
  end
  out
end

fn split_target(target: Text) : (Text, List((Text, Text)))
  parts = target.split("?")
  raw_path = parts.first or "/"
  norm_path = if raw_path.starts_with?("/"): raw_path else: "/#{raw_path}"
  q = if parts.size > 1: parse_query_string(parts.drop(1).join("?")) else: []
  (norm_path, q)
end

fn make_request(method: Text, target: Text) : Request
  (p, q) = split_target(target)
  Request(
    method: method.ascii_uppercase,
    path: p,
    query: q,
    headers: [],
    body: "".bytes,
    peer: "127.0.0.1:0"
  )
end

fn get(target: Text) : Request
  make_request("GET", target)
end

fn post(target: Text) : Request
  make_request("POST", target)
end

fn put(target: Text) : Request
  make_request("PUT", target)
end

fn patch(target: Text) : Request
  make_request("PATCH", target)
end

fn delete(target: Text) : Request
  make_request("DELETE", target)
end

fn replace_ci_header(headers: List((Text, Text)), name: Text, value: Text) : List((Text, Text))
  lowered = name.ascii_lowercase
  headers.filter(fn(h) h.0.ascii_lowercase != lowered end).append((name, value))
end

fn with_header(req: Request, name: Text, value: Text) : Request
  var changed = req
  changed.headers = replace_ci_header(req.headers, name, value)
  changed
end

fn add_header(req: Request, name: Text, value: Text) : Request
  var changed = req
  changed.headers = req.headers.append((name, value))
  changed
end

fn with_bearer(req: Request, token: Text) : Request
  with_header(req, "Authorization", "Bearer #{token}")
end

fn with_query(req: Request, name: Text, value: Text) : Request
  var changed = req
  changed.query = req.query.append((name, value))
  changed
end

fn with_bytes(req: Request, body: Bytes, content_type: Text) : Request
  var changed = req
  changed.headers = replace_ci_header(req.headers, "Content-Type", content_type)
  changed.body = body
  changed
end

fn with_text(req: Request, body: Text) : Request
  with_bytes(req, body.bytes, "text/plain; charset=utf-8")
end

fn with_json[T](req: Request, value: T) : Request where T: Json
  with_bytes(req, Json.encode(value).bytes, "application/json")
end

fn bearer_token(req: Request) : Option(Text)
  raw = (try header(req, "Authorization")).trim
  return None if raw.byte_count < 8
  case raw.drop_prefix("Bearer ")
    Some(tok):
      trimmed = tok.trim
      if trimmed.empty?: None else: Some(trimmed)
    None:
      case raw.drop_prefix("bearer ")
        Some(tok):
          trimmed = tok.trim
          if trimmed.empty?: None else: Some(trimmed)
        None: None
      end
  end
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

fn encoded_json_response(status: Int, value: Json.Json) : Response
  Response(
    status: status,
    headers: [("content-type", "application/json; charset=utf-8")],
    body: value.to_text.bytes
  )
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

fn redirect_see_other(location: Text) : Response
  Response(status: 303, headers: [("location", location)], body: "".bytes)
end

fn no_content() : Response
  Response(status: 204, headers: [], body: "".bytes)
end

fn sanitize_sse_line(raw: Text) : Text
  raw.replace("\r", "").replace("\n", "")
end

fn format_sse_event(ev: SseEvent) : Text
  head_event = case ev.event
    Some(name):
      clean = sanitize_sse_line(name).trim
      if clean.empty?: "" else: "event: #{clean}\n"
    None: ""
  end
  head_id = case ev.id
    Some(ident):
      clean = sanitize_sse_line(ident).trim
      if clean.empty?: "" else: "id: #{clean}\n"
    None: ""
  end
  normalized = ev.data.replace("\r\n", "\n").replace("\r", "\n")
  lines = normalized.split("\n")
  body = if lines.empty?
    "data: \n"
  else
    lines.map(fn(line) "data: #{line}\n" end).join("")
  end
  "#{head_event}#{head_id}#{body}\n"
end

fn sse_response(events: List(SseEvent)) : Response
  payload = events.map(format_sse_event).join("")
  Response(
    status: 200,
    headers: [("content-type", "text/event-stream; charset=utf-8"), ("cache-control", "no-cache")],
    body: payload.bytes
  )
end

fn with_header(resp: Response, name: Text, value: Text) : Response
  var changed = resp
  changed.headers = replace_ci_header(resp.headers, name, value)
  changed
end

fn add_header(resp: Response, name: Text, value: Text) : Response
  var changed = resp
  changed.headers = resp.headers.append((name, value))
  changed
end

fn ok?(resp: Response) : Bool
  200 <= resp.status and resp.status < 300
end

fn header(req: Request, name: Text) : Option(Text)
  lowered = name.ascii_lowercase
  req.headers.find(fn(h) h.0.ascii_lowercase == lowered end).map(fn(h) h.1 end)
end

fn header(resp: Response, name: Text) : Option(Text)
  lowered = name.ascii_lowercase
  resp.headers.find(fn(h) h.0.ascii_lowercase == lowered end).map(fn(h) h.1 end)
end

fn headers_named(req: Request, name: Text) : List(Text)
  lowered = name.ascii_lowercase
  req.headers.filter(fn(h) h.0.ascii_lowercase == lowered end).map(fn(h) h.1 end)
end

fn headers_named(resp: Response, name: Text) : List(Text)
  lowered = name.ascii_lowercase
  resp.headers.filter(fn(h) h.0.ascii_lowercase == lowered end).map(fn(h) h.1 end)
end

fn query_param(req: Request, name: Text) : Option(Text)
  req.query.find(fn(q) q.0 == name end).map(fn(q) q.1 end)
end

fn body_text(req: Request) : Option(Text)
  req.body.decode_utf8
end

fn body_text(resp: Response) : Option(Text)
  resp.body.decode_utf8
end

fn body_json[T](resp: Response) : Result(T, Json.JsonDecodeError) where T: Json
  case resp.body.decode_utf8
    None: Error(Json.NotUtf8)
    Some(txt): Json.decode[T](txt)
  end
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
