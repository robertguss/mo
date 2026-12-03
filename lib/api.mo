## Declarative HTTP/REST API request, response, routing and validation helpers.
module Api
expose Request(..),
Response(..),
Effect(..),
RouteSpec(..),
SsePublish(..),
SseRelay(..),
request,
get,
post,
put,
patch,
delete,
with_header,
add_header,
with_bearer,
with_query,
with_json,
with_text,
with_bytes,
header,
headers_named,
bearer_token,
query_param,
text,
ok?,
json,
response,
json_response,
text_response,
html_response,
no_content,
redirect,
redirect_see_other,
redirect_with,
sse_response,
sse_stream,
sse_stream_with,
sse_relay_stream,
websocket,
websocket_with,
with_ws_connect,
with_ws_close,
with_sse_subscribe,
with_sse_relay,
with_sse_publish,
with_sse_publish_json,
with_job,
with_job_json,
sse_subscribe_topics,
sse_relay_spec,
sse_published_events,
spawned_jobs,
percent_decode,
parse_query_string,
match_path,
parse_path_int,
parse_path_byte,
parse_path_bigint,
parse_path_decimal,
parse_path_bool,
parse_path_text,
require_query_int,
require_query_byte,
require_query_bigint,
require_query_decimal,
require_query_float,
require_query_bool,
require_query_text,
optional_query_int,
optional_query_byte,
optional_query_bigint,
optional_query_decimal,
optional_query_float,
optional_query_bool,
optional_query_text,
encoded_json_response,
body_decode_error,
domain_error_response,
not_found_response,
method_not_allowed_response,
sqlite_open_error_response,
cors_preflight,
apply_cors,
openapi_docs_html,
serve_static_fake,
encode_job_payload,
encode_job_payload_bytes,
parse_job_payload,
parse_job_payload_bytes,
job_decode_error,
unknown_job_error,
sqlite_job_error,
render_json
use Json

struct Request
  method: Text
  path: Text
  query: List((Text, Text))
  headers: List((Text, Text))
  body: Bytes
end

struct Response
  status: Int
  headers: List((Text, Text))
  body: Bytes
  effects: List(Effect)
end

## Metadata describing one declared route on an `api` block.
struct RouteSpec
  method: Text
  path_template: Text
  auth_mode: Text
  has_json_body?: Bool
  job_names: List(Text)
end

## A server-side Server-Sent Events publish directive attached to an HTTP response.
struct SsePublish
  topic: Text
  event: Option(Text)
  data: Text
end

## Server-side outbound HTTP-to-SSE streaming relay directive attached to an HTTP response.
struct SseRelay
  method: Text
  url: Text
  headers: List((Text, Text))
  body: Text
  mode: Text
  idle_timeout_ms: Int
  token_event: Option(Text)
  done_event: Option(Text)
  done_data: Option(Text)
  error_event: Option(Text)
end

## Typed server runtime effect attached to an `Api.Response`.
enum Effect
  SseSubscribe(topics: List(Text), last_event_id: Option(Text))
  SsePublishEffect(topic: Text, event: Option(Text), data: Text)
  SseRelayEffect(spec: SseRelay)
  WebSocketUpgrade(topics: List(Text), to: Text, on_connect: Option(Text), on_close: Option(Text))
  SpawnJob(name: Text, payload: Bytes)
end

fn hex_nibble(b: Int) : Option(Int)
  return Some(b - 48) if b >= 48 and b <= 57
  return Some(b - 55) if b >= 65 and b <= 70
  return Some(b - 87) if b >= 97 and b <= 102
  None
end

## Decodes a percent-encoded UTF-8 string (`%XX`), optionally turning `+` into `' '`.
fn percent_decode(raw: Text, plus_space?: Bool) : Option(Text)
  examples
    percent_decode("hello%20world", false) == Some("hello world")
    percent_decode("a+b%26c", true) == Some("a b&c")
    percent_decode("n%C3%A9", false) == Some("né")
    percent_decode("%ZZ", false) == None
    percent_decode("%C3", false) == None
  end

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

## Parses a raw query string (`a=1&b=two%20words`) into decoded `(key, value)` pairs.
fn parse_query_string(raw: Text) : List((Text, Text))
  examples
    parse_query_string("") == []
    parse_query_string("limit=10&q=a+b") == [("limit", "10"), ("q", "a b")]
  end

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

## Builds an incoming API request with method and path (splitting any `?query` suffix).
fn request(method: Text, target: Text) : Request
  examples
    request("GET", "/users?limit=5").path == "/users"
    request("GET", "/users?limit=5").query == [("limit", "5")]
  end

  (p, q) = split_target(target)
  Request(method: method.ascii_uppercase, path: p, query: q, headers: [], body: "".bytes)
end

fn get(target: Text) : Request
  request("GET", target)
end

fn post(target: Text) : Request
  request("POST", target)
end

fn put(target: Text) : Request
  request("PUT", target)
end

fn patch(target: Text) : Request
  request("PATCH", target)
end

fn delete(target: Text) : Request
  request("DELETE", target)
end

fn replace_ci_header(headers: List((Text, Text)), name: Text, value: Text) : List((Text, Text))
  low = name.ascii_lowercase
  headers.filter(fn(h) h.0.ascii_lowercase != low end).append((name, value))
end

## Adds or replaces a header on a request.
fn with_header(req: Request, name: Text, value: Text) : Request
  var next = req
  next.headers = replace_ci_header(req.headers, name, value)
  next
end

## Appends a header on a request without replacing existing headers of the same name.
fn add_header(req: Request, name: Text, value: Text) : Request
  var next = req
  next.headers = req.headers.append((name, value))
  next
end

## Sets `Authorization: Bearer <token>` on a request.
fn with_bearer(req: Request, token: Text) : Request
  with_header(req, "Authorization", "Bearer #{token}")
end

## Appends a query parameter to a request.
fn with_query(req: Request, name: Text, value: Text) : Request
  var next = req
  next.query = req.query.append((name, value))
  next
end

## Sets a JSON-encoded request body using the `Json` ability and `Content-Type: application/json`.
fn with_json(req: Request, value: T) : Request where T: Json
  with_bytes(req, Json.encode(value).bytes, "application/json")
end

## Sets a UTF-8 text request body and `Content-Type: text/plain; charset=utf-8`.
fn with_text(req: Request, body: Text) : Request
  with_bytes(req, body.bytes, "text/plain; charset=utf-8")
end

## Sets a raw `Bytes` request body and `Content-Type`.
fn with_bytes(req: Request, body: Bytes, content_type: Text) : Request
  var next = req
  next.headers = replace_ci_header(req.headers, "Content-Type", content_type)
  next.body = body
  next
end

## Reads a header from a request, ignoring ASCII case.
fn header(req: Request, name: Text) : Option(Text)
  low = name.ascii_lowercase
  req.headers.find(fn(h) h.0.ascii_lowercase == low end).map(fn(h) h.1 end)
end

## Reads all header values matching `name` from a request, ignoring ASCII case.
fn headers_named(req: Request, name: Text) : List(Text)
  low = name.ascii_lowercase
  req.headers.filter(fn(h) h.0.ascii_lowercase == low end).map(fn(h) h.1 end)
end

## Extracts a bearer token from `Authorization: Bearer <token>`.
fn bearer_token(req: Request) : Option(Text)
  examples
    get("/me").with_bearer("s3cr3t").bearer_token == Some("s3cr3t")
    get("/me").with_header("authorization", "bearer abc").bearer_token == Some("abc")
    get("/me").bearer_token == None
  end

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

## Reads a query parameter by exact name.
fn query_param(req: Request, name: Text) : Option(Text)
  req.query.find(fn(p) p.0 == name end).map(fn(p) p.1 end)
end

## Decodes the request body as UTF-8 text.
fn text(req: Request) : Option(Text)
  req.body.decode_utf8
end

## Builds a custom HTTP response.
fn response(status: Int, headers: List((Text, Text)), body: Bytes) : Response
  Response(status: status, headers: headers, body: body, effects: [])
end

## Builds a JSON response from any value whose type has `Json`.
fn json_response(status: Int, value: T) : Response where T: Json
  encoded_json_response(status, value.to_json)
end

## Builds a plain-text UTF-8 response.
fn text_response(status: Int, body: Text) : Response
  Response(
    status: status,
    headers: [("Content-Type", "text/plain; charset=utf-8")],
    body: body.bytes,
    effects: []
  )
end

## Builds an HTML UTF-8 response.
fn html_response(status: Int, html: Text) : Response
  Response(
    status: status,
    headers: [("Content-Type", "text/html; charset=utf-8")],
    body: html.bytes,
    effects: []
  )
end

## Builds a `204 No Content` response.
fn no_content() : Response
  Response(status: 204, headers: [], body: "".bytes, effects: [])
end

## Builds a `302 Found` redirect response.
fn redirect(location: Text) : Response
  Response(status: 302, headers: [("Location", location)], body: "".bytes, effects: [])
end

## Builds a `303 See Other` redirect response.
fn redirect_see_other(location: Text) : Response
  Response(status: 303, headers: [("Location", location)], body: "".bytes, effects: [])
end

## Builds an HTTP redirect response with an explicit 3xx redirect status (`301`, `302`, `303`, `307`, or `308`).
fn redirect_with(status: Int, location: Text) : Response
  if status != 301 and status != 302 and status != 303 and status != 307 and status != 308
    stop "Api.redirect_with requires status 301, 302, 303, 307 or 308"
  end
  Response(status: status, headers: [("Location", location)], body: "".bytes, effects: [])
end

fn sanitize_sse_line(raw: Text) : Text
  raw.replace("\r", "").replace("\n", "")
end

fn normalize_sse_topics(topics: List(Text)) : List(Text)
  var out = []
  for raw in topics
    clean = sanitize_sse_line(raw).trim
    if not clean.empty? and not out.contains?(clean)
      out = out.append(clean)
    end
  end
  out
end

fn format_sse_frame(event: (Option(Text), Text)) : Text
  head = case event.0
    Some(name):
      clean = sanitize_sse_line(name).trim
      if clean.empty?: "" else: "event: #{clean}\n"
    None: ""
  end
  normalized_data = event.1.replace("\r\n", "\n").replace("\r", "\n")
  data_lines = normalized_data.split("\n")
  body = if data_lines.empty?
    "data: \n"
  else
    data_lines.map(fn(line) "data: #{line}\n" end).join("")
  end
  "#{head}#{body}\n"
end

## Builds a `200 OK` Server-Sent Events (`text/event-stream`) response.
fn sse_response(events: List((Option(Text), Text))) : Response
  payload = events.map(format_sse_frame).join("")
  Response(
    status: 200,
    headers: [("Content-Type", "text/event-stream"), ("Cache-Control", "no-cache")],
    body: payload.bytes,
    effects: []
  )
end

## Adds or replaces a header on a response.
fn with_header(res: Response, name: Text, value: Text) : Response
  var next = res
  next.headers = replace_ci_header(res.headers, name, value)
  next
end

## Appends a header on a response without overwriting existing headers of the same name.
fn add_header(res: Response, name: Text, value: Text) : Response
  var next = res
  next.headers = res.headers.append((name, value))
  next
end

## Whether a response has a 2xx status code.
fn ok?(res: Response) : Bool
  200 <= res.status and res.status < 300
end

## Reads a header from a response, ignoring ASCII case.
fn header(res: Response, name: Text) : Option(Text)
  low = name.ascii_lowercase
  res.headers.find(fn(h) h.0.ascii_lowercase == low end).map(fn(h) h.1 end)
end

## Reads all header values matching `name` from a response, ignoring ASCII case.
fn headers_named(res: Response, name: Text) : List(Text)
  low = name.ascii_lowercase
  res.headers.filter(fn(h) h.0.ascii_lowercase == low end).map(fn(h) h.1 end)
end

fn ensure_sse_headers(res: Response) : Response
  var next = res
  if next.header("Content-Type") == None
    next = next.with_header("Content-Type", "text/event-stream; charset=utf-8")
  end
  if next.header("Cache-Control") == None
    next = next.with_header("Cache-Control", "no-cache, no-transform")
  end
  if next.header("X-Accel-Buffering") == None
    next = next.with_header("X-Accel-Buffering", "no")
  end
  next
end

fn sanitize_opt_target(raw_opt: Option(Text)) : Option(Text)
  case raw_opt
    Some(raw):
      clean = sanitize_sse_line(raw).trim
      if clean.empty?: None else: Some(clean)
    None: None
  end
end

fn without_sse_subscribe(effects: List(Effect)) : List(Effect)
  effects.filter(fn(eff)
    case eff
      SseSubscribe(topics: _, last_event_id: _): false
      SsePublishEffect(topic: _, event: _, data: _) | SseRelayEffect(spec: _) | WebSocketUpgrade(
        topics: _,
        to: _,
        on_connect: _,
        on_close: _
      ) | SpawnJob(name: _, payload: _): true
    end
  end)
end

fn without_sse_relay(effects: List(Effect)) : List(Effect)
  effects.filter(fn(eff)
    case eff
      SseRelayEffect(spec: _): false
      SseSubscribe(topics: _, last_event_id: _) | SsePublishEffect(topic: _, event: _, data: _) | WebSocketUpgrade(
        topics: _,
        to: _,
        on_connect: _,
        on_close: _
      ) | SpawnJob(name: _, payload: _): true
    end
  end)
end

## Upgrades a `Response` into a persistent chunked SSE subscription in `mo serve`
## for all non-empty deduplicated `topics`, optionally replaying missed events since `last_event_id`.
fn with_sse_subscribe(res: Response, topics: List(Text), last_event_id: Option(Text)) : Response
  clean_topics = normalize_sse_topics(topics)
  return res if clean_topics.empty?
  clean_id = sanitize_opt_target(last_event_id)
  var next = Response(
    status: res.status,
    headers: res.headers,
    body: res.body,
    effects: without_sse_subscribe(res.effects).append(
      SseSubscribe(topics: clean_topics, last_event_id: clean_id)
    )
  )
  ensure_sse_headers(next)
end

## Accepts a WebSocket from a `get` route in `mo serve`, optionally calling `on_connect`
## (empty body) and `on_close` (`{"code": <code>}`) `post` routes on connect and disconnect.
fn websocket_with(topics: List(Text), to: Text, on_connect: Option(Text), on_close: Option(Text)) : Response
  clean_topics = normalize_sse_topics(topics)
  clean_to = sanitize_sse_line(to).trim
  Response(
    status: 101,
    headers: [],
    body: "".bytes,
    effects: [
      WebSocketUpgrade(
        topics: clean_topics,
        to: clean_to,
        on_connect: sanitize_opt_target(on_connect),
        on_close: sanitize_opt_target(on_close)
      )
    ]
  )
end

## Accepts a WebSocket from a `get` route in `mo serve`. The socket hears the data of every event
## published to `topics`, and each frame it sends runs the `post` route at `to` with the message
## body (`text/plain; charset=utf-8` for text, `application/octet-stream` for binary); non-empty
## responses return as WebSocket frames (`OP_BINARY` for `application/octet-stream`, `OP_TEXT` otherwise).
fn websocket(topics: List(Text), to: Text) : Response
  websocket_with(topics, to, None, None)
end

## Attaches a `post` lifecycle hook route path invoked when an upgraded WebSocket connects.
fn with_ws_connect(res: Response, path: Text) : Response
  clean_path = sanitize_opt_target(Some(path))
  updated = res.effects.map(fn(eff)
    case eff
      WebSocketUpgrade(topics: ts, to: dst, on_connect: _, on_close: ocl): WebSocketUpgrade(
        topics: ts,
        to: dst,
        on_connect: clean_path,
        on_close: ocl
      )
      SseSubscribe(topics: _, last_event_id: _) | SsePublishEffect(topic: _, event: _, data: _) | SseRelayEffect(
        spec: _
      ) | SpawnJob(name: _, payload: _): eff
    end
  end)
  Response(status: res.status, headers: res.headers, body: res.body, effects: updated)
end

## Attaches a `post` lifecycle hook route path invoked (`{"code": <code>}`) when a WebSocket closes.
fn with_ws_close(res: Response, path: Text) : Response
  clean_path = sanitize_opt_target(Some(path))
  updated = res.effects.map(fn(eff)
    case eff
      WebSocketUpgrade(topics: ts, to: dst, on_connect: oc, on_close: _): WebSocketUpgrade(
        topics: ts,
        to: dst,
        on_connect: oc,
        on_close: clean_path
      )
      SseSubscribe(topics: _, last_event_id: _) | SsePublishEffect(topic: _, event: _, data: _) | SseRelayEffect(
        spec: _
      ) | SpawnJob(name: _, payload: _): eff
    end
  end)
  Response(status: res.status, headers: res.headers, body: res.body, effects: updated)
end

## Builds a persistent streaming `200 OK` Server-Sent Events response subscribed to `topics`,
## optionally setting browser `retry:` interval, `Last-Event-ID` catchup cursor, and initial events.
fn sse_stream_with(
  topics: List(Text),
  last_event_id: Option(Text),
  retry_ms: Option(Int),
  initial_events: List((Option(Text), Text))
) : Response
  retry_prefix = case retry_ms
    Some(ms) if ms >= 0: "retry: #{ms}\n\n"
    Some(_) | None: ""
  end
  payload = "#{retry_prefix}#{initial_events.map(format_sse_frame).join("")}"
  base = Response(
    status: 200,
    headers: [
      ("Content-Type", "text/event-stream; charset=utf-8"),
      ("Cache-Control", "no-cache, no-transform"),
      ("X-Accel-Buffering", "no")
    ],
    body: payload.bytes,
    effects: []
  )
  with_sse_subscribe(base, topics, last_event_id)
end

## Builds a persistent streaming `200 OK` Server-Sent Events response subscribed to `topics`.
fn sse_stream(topics: List(Text), initial_events: List((Option(Text), Text))) : Response
  sse_stream_with(topics, None, None, initial_events)
end

fn relay_auth_field(name: Text, value: Json) : Text
  key = Json.String(name).to_text
  "#{key}:#{value.to_text}"
end

fn optional_json_text(value: Option(Text)) : Json
  case value
    Some(text): Json.String(text)
    None: Json.Null
  end
end

## Upgrades a `Response` into a live server-relayed Server-Sent Events stream in `mo serve`.
## Requires a `Network` capability whose allowlist permits `relay.url`. When allowed, `mo serve`
## flushes `res.body` first, opens the upstream HTTP/HTTPS request with per-chunk idle timeout,
## and streams SSE frames/deltas until completion or error. When disallowed, emits the sanitized
## error SSE event and leaves no relay effect attached.
fn with_sse_relay(res: Response, net: Network, relay: SseRelay) : Response
  fields = [
    relay_auth_field("method", Json.String(relay.method)),
    relay_auth_field("url", Json.String(relay.url)),
    relay_auth_field(
      "headers",
      Json.Array(relay.headers.map(fn(h) Json.Array([Json.String(h.0), Json.String(h.1)]) end))
    ),
    relay_auth_field("body", Json.String(relay.body)),
    relay_auth_field("mode", Json.String(relay.mode)),
    relay_auth_field("idle_timeout_ms", Json.int(relay.idle_timeout_ms)),
    relay_auth_field("token_event", optional_json_text(relay.token_event)),
    relay_auth_field("done_event", optional_json_text(relay.done_event)),
    relay_auth_field("done_data", optional_json_text(relay.done_data)),
    relay_auth_field("error_event", optional_json_text(relay.error_event))
  ].join(",")
  directive = "{#{fields}}"
  if not net.authorize_relay_raw(directive)
    err_frame = format_sse_frame((relay.error_event, "{\"error\":\"upstream_connect_failed\"}"))
    combined = res.body.concat(err_frame.bytes)
    next = Response(
      status: res.status,
      headers: res.headers.filter(fn(h) h.0.ascii_lowercase != "x-mo-sse-relay" end),
      body: combined,
      effects: without_sse_relay(res.effects)
    )
    return ensure_sse_headers(next)
  end
  next = Response(
    status: res.status,
    headers: res.headers,
    body: res.body,
    effects: without_sse_relay(res.effects).append(SseRelayEffect(spec: relay))
  )
  ensure_sse_headers(next)
end

## Builds a `200 OK` Server-Sent Events response that immediately emits `initial_events` and then
## streams live upstream deltas/events according to `relay`, authorized by `net`.
fn sse_relay_stream(net: Network, initial_events: List((Option(Text), Text)), relay: SseRelay) : Response
  payload = initial_events.map(format_sse_frame).join("")
  base = Response(
    status: 200,
    headers: [
      ("Content-Type", "text/event-stream; charset=utf-8"),
      ("Cache-Control", "no-cache, no-transform"),
      ("X-Accel-Buffering", "no")
    ],
    body: payload.bytes,
    effects: []
  )
  with_sse_relay(base, net, relay)
end

## Attaches a server-side SSE publish effect for `topic` onto any HTTP response.
## `mo serve` broadcasts attached events to matching SSE and WebSocket subscribers on 2xx responses.
fn with_sse_publish(res: Response, topic: Text, event: Option(Text), data: Text) : Response
  clean_topic = sanitize_sse_line(topic).trim
  return res if clean_topic.empty?
  clean_event = sanitize_opt_target(event)
  Response(
    status: res.status,
    headers: res.headers,
    body: res.body,
    effects: res.effects.append(
      SsePublishEffect(topic: clean_topic, event: clean_event, data: data)
    )
  )
end

## Attaches a JSON-encoded server-side SSE publish effect onto an HTTP response.
fn with_sse_publish_json(res: Response, topic: Text, event: Text, payload: Json) : Response
  with_sse_publish(res, topic, Some(event), payload.to_text)
end

## Enqueues a named background `job "name" handler` after a 2xx/3xx response flushes
## or a WebSocket upgrade succeeds.
fn with_job(res: Response, name: Text, payload: Bytes) : Response
  clean_name = sanitize_sse_line(name).trim
  return res if clean_name.empty?
  Response(
    status: res.status,
    headers: res.headers,
    body: res.body,
    effects: res.effects.append(SpawnJob(name: clean_name, payload: payload))
  )
end

## Enqueues a named background `job "name" handler` execution with a JSON-encoded payload.
fn with_job_json(res: Response, name: Text, payload: T) : Response where T: Json
  with_job(res, name, payload.to_json.to_text.bytes)
end

## Returns the subscribed SSE or WebSocket topics requested by an `Api.Response` (for `ApiTest.send`).
fn sse_subscribe_topics(res: Response) : List(Text)
  var out = []
  for eff in res.effects
    case eff
      SseSubscribe(topics: ts, last_event_id: _):
        if res.status != 101
          out = ts
        end
      WebSocketUpgrade(topics: ts, to: _, on_connect: _, on_close: _):
        if res.status == 101
          out = ts
        end
      SsePublishEffect(topic: _, event: _, data: _) | SseRelayEffect(spec: _) | SpawnJob(
        name: _,
        payload: _
      ): Unit
    end
  end
  out
end

## Returns all SSE publish effects attached to an `Api.Response` (for `ApiTest.send`).
fn sse_published_events(res: Response) : List(SsePublish)
  var out = []
  for eff in res.effects
    case eff
      SsePublishEffect(topic: topic, event: event, data: data) if not topic.empty?: out = out.append(
        SsePublish(topic: topic, event: event, data: data)
      )
      SsePublishEffect(topic: _, event: _, data: _) | SseSubscribe(topics: _, last_event_id: _) | SseRelayEffect(
        spec: _
      ) | WebSocketUpgrade(topics: _, to: _, on_connect: _, on_close: _) | SpawnJob(
        name: _,
        payload: _
      ): Unit
    end
  end
  out
end

## Returns the outbound SSE relay effect attached to an `Api.Response` (for `ApiTest.send`).
fn sse_relay_spec(res: Response) : Option(SseRelay)
  var found = None
  for eff in res.effects
    case eff
      SseRelayEffect(spec: s) if not s.method.empty? and not s.url.empty? and not s.mode.empty?: found =
      Some(s)
      SseRelayEffect(spec: _) | SseSubscribe(topics: _, last_event_id: _) | SsePublishEffect(
        topic: _,
        event: _,
        data: _
      ) | WebSocketUpgrade(topics: _, to: _, on_connect: _, on_close: _) | SpawnJob(
        name: _,
        payload: _
      ): Unit
    end
  end
  found
end

## Returns all background `SpawnJob` directives attached to an `Api.Response` (for `ApiTest.send`).
fn spawned_jobs(res: Response) : List((Text, Bytes))
  var out = []
  for eff in res.effects
    case eff
      SpawnJob(name: name, payload: payload) if not name.empty?: out = out.append((name, payload))
      SpawnJob(name: _, payload: _) | SseSubscribe(topics: _, last_event_id: _) | SsePublishEffect(
        topic: _,
        event: _,
        data: _
      ) | SseRelayEffect(spec: _) | WebSocketUpgrade(topics: _, to: _, on_connect: _, on_close: _): Unit
    end
  end
  out
end

## Decodes a response's body as UTF-8 text (or empty string if non-UTF-8).
fn text(res: Response) : Text
  res.body.decode_utf8 or ""
end

## Parses a response's body as dynamic `Json`.
fn json(res: Response) : Result(Json, Json.JsonError)
  Json.parse(res.body.decode_utf8 or "")
end

fn path_segments(p: Text) : List(Text)
  trimmed = if p.byte_count > 1 and p.ends_with?("/")
    p.drop_suffix("/") or p
  else
    p
  end
  return [] if trimmed == "/" or trimmed.empty?
  rest = trimmed.drop_prefix("/") or trimmed
  rest.split("/")
end

## Matches a route template (`/users/:id`) against a request path, returning decoded `:param` values.
fn match_path(pattern: Text, actual_path: Text) : Option(List(Text))
  examples
    match_path("/health", "/health") == Some([])
    match_path("/users/:id", "/users/42") == Some(["42"])
    match_path("/users/:id", "/users/42/") == Some(["42"])
    match_path("/files/:name", "/files/hello%20world") == Some(["hello world"])
    match_path("/users/:id", "/posts/42") == None
    match_path("/users/:id", "/users/42/extra") == None
  end

  pat_segs = path_segments(pattern)
  act_segs = path_segments(actual_path)
  return None if pat_segs.size != act_segs.size
  var captured = []
  var i = 0
  while i < pat_segs.size
    pat = pat_segs.get(i) or ""
    act = act_segs.get(i) or ""
    if pat.starts_with?(":")
      return None if act.empty?
      val = try percent_decode(act, false)
      captured = captured.append(val)
    else
      dec = try percent_decode(act, false)
      return None if dec != pat
    end
    i += 1
  end
  Some(captured)
end

## Renders a `Json` value to compact UTF-8 text.
fn render_json(body_json: Json) : Text
  body_json.to_text
end

## Builds a JSON response from an already-constructed `Json` value.
fn encoded_json_response(status: Int, body_json: Json) : Response
  Response(
    status: status,
    headers: [("Content-Type", "application/json")],
    body: body_json.to_text.bytes,
    effects: []
  )
end

fn validation_failure(pointer: Text, reason: Text) : Response
  encoded_json_response(
    422,
    Json.Object({
      "error": Json.String("validation_error"),
      "pointer": Json.String(pointer),
      "reason": Json.String(reason)
    })
  )
end

fn parse_big_scalar(raw: Text) : Option(BigInt)
  return None if raw.empty?
  ok_chars = raw.chars.all?(fn(c) c.ascii_digit? or c == '-' end)
  return None if not ok_chars
  case Json.decode[BigInt]("\"#{raw}\"")
    Ok(v): Some(v)
    Error(_): None
  end
end

fn parse_bool_scalar(raw: Text) : Option(Bool)
  if raw == "true"
    Some(true)
  else if raw == "false"
    Some(false)
  else
    None
  end
end

fn parse_byte_scalar(raw: Text) : Option(Byte)
  n = try raw.to_int
  return None if n < 0 or n > 255
  n.to_byte
end

fn parse_path_int(raw: Text, name: Text) : Result(Int, Response)
  case raw.to_int
    Some(v): Ok(v)
    None: Error(validation_failure("/path/#{name}", "expected integer"))
  end
end

fn parse_path_byte(raw: Text, name: Text) : Result(Byte, Response)
  case parse_byte_scalar(raw)
    Some(v): Ok(v)
    None: Error(validation_failure("/path/#{name}", "expected byte 0..255"))
  end
end

fn parse_path_bigint(raw: Text, name: Text) : Result(BigInt, Response)
  case parse_big_scalar(raw)
    Some(v): Ok(v)
    None: Error(validation_failure("/path/#{name}", "expected integer"))
  end
end

fn parse_path_decimal(raw: Text, name: Text) : Result(Decimal, Response)
  case raw.to_decimal
    Some(v): Ok(v)
    None: Error(validation_failure("/path/#{name}", "expected decimal"))
  end
end

fn parse_path_bool(raw: Text, name: Text) : Result(Bool, Response)
  case parse_bool_scalar(raw)
    Some(v): Ok(v)
    None: Error(validation_failure("/path/#{name}", "expected true or false"))
  end
end

fn parse_path_text(raw: Text, _name: Text) : Result(Text, Response)
  Ok(raw)
end

fn require_query_raw(req: Request, name: Text) : Result(Text, Response)
  case query_param(req, name)
    Some(v): Ok(v)
    None: Error(validation_failure("/query/#{name}", "missing required query parameter"))
  end
end

fn require_query_int(req: Request, name: Text) : Result(Int, Response)
  raw = try require_query_raw(req, name)
  case raw.to_int
    Some(v): Ok(v)
    None: Error(validation_failure("/query/#{name}", "expected integer"))
  end
end

fn require_query_byte(req: Request, name: Text) : Result(Byte, Response)
  raw = try require_query_raw(req, name)
  case parse_byte_scalar(raw)
    Some(v): Ok(v)
    None: Error(validation_failure("/query/#{name}", "expected byte 0..255"))
  end
end

fn require_query_bigint(req: Request, name: Text) : Result(BigInt, Response)
  raw = try require_query_raw(req, name)
  case parse_big_scalar(raw)
    Some(v): Ok(v)
    None: Error(validation_failure("/query/#{name}", "expected integer"))
  end
end

fn require_query_decimal(req: Request, name: Text) : Result(Decimal, Response)
  raw = try require_query_raw(req, name)
  case raw.to_decimal
    Some(v): Ok(v)
    None: Error(validation_failure("/query/#{name}", "expected decimal"))
  end
end

fn require_query_float(req: Request, name: Text) : Result(Float, Response)
  raw = try require_query_raw(req, name)
  case raw.to_float
    Some(v):
      if v.nan? or v.infinite?
        Error(validation_failure("/query/#{name}", "expected finite float"))
      else
        Ok(v)
      end
    None: Error(validation_failure("/query/#{name}", "expected float"))
  end
end

fn require_query_bool(req: Request, name: Text) : Result(Bool, Response)
  raw = try require_query_raw(req, name)
  case parse_bool_scalar(raw)
    Some(v): Ok(v)
    None: Error(validation_failure("/query/#{name}", "expected true or false"))
  end
end

fn require_query_text(req: Request, name: Text) : Result(Text, Response)
  require_query_raw(req, name)
end

fn optional_query_int(req: Request, name: Text) : Result(Option(Int), Response)
  case query_param(req, name)
    None: Ok(None)
    Some(raw):
      case raw.to_int
        Some(v): Ok(Some(v))
        None: Error(validation_failure("/query/#{name}", "expected integer"))
      end
  end
end

fn optional_query_byte(req: Request, name: Text) : Result(Option(Byte), Response)
  case query_param(req, name)
    None: Ok(None)
    Some(raw):
      case parse_byte_scalar(raw)
        Some(v): Ok(Some(v))
        None: Error(validation_failure("/query/#{name}", "expected byte 0..255"))
      end
  end
end

fn optional_query_bigint(req: Request, name: Text) : Result(Option(BigInt), Response)
  case query_param(req, name)
    None: Ok(None)
    Some(raw):
      case parse_big_scalar(raw)
        Some(v): Ok(Some(v))
        None: Error(validation_failure("/query/#{name}", "expected integer"))
      end
  end
end

fn optional_query_decimal(req: Request, name: Text) : Result(Option(Decimal), Response)
  case query_param(req, name)
    None: Ok(None)
    Some(raw):
      case raw.to_decimal
        Some(v): Ok(Some(v))
        None: Error(validation_failure("/query/#{name}", "expected decimal"))
      end
  end
end

fn optional_query_float(req: Request, name: Text) : Result(Option(Float), Response)
  case query_param(req, name)
    None: Ok(None)
    Some(raw):
      case raw.to_float
        Some(v):
          if v.nan? or v.infinite?
            Error(validation_failure("/query/#{name}", "expected finite float"))
          else
            Ok(Some(v))
          end
        None: Error(validation_failure("/query/#{name}", "expected float"))
      end
  end
end

fn optional_query_bool(req: Request, name: Text) : Result(Option(Bool), Response)
  case query_param(req, name)
    None: Ok(None)
    Some(raw):
      case parse_bool_scalar(raw)
        Some(v): Ok(Some(v))
        None: Error(validation_failure("/query/#{name}", "expected true or false"))
      end
  end
end

fn optional_query_text(req: Request, name: Text) : Result(Option(Text), Response)
  Ok(query_param(req, name))
end

## Formats a `Json.JsonDecodeError` on an incoming request body as a `422` validation response.
fn body_decode_error(err: Json.JsonDecodeError) : Response
  case err
    Json.NotUtf8: validation_failure("/body", "request body is not valid UTF-8")
    Json.Syntax(pe): validation_failure("/body", "#{pe}")
    Json.Mismatch(path: ptr, message: reason):
      p = if ptr.empty?: "/body" else: "/body#{ptr}"
      validation_failure(p, reason)
  end
end

## Formats a domain error variant's `Json` encoding with its mapped HTTP status code.
fn domain_error_response(status: Int, err_json: Json) : Response
  case err_json
    Json.String(code): encoded_json_response(status, Json.Object({"error": Json.String(code)}))
    Json.Object(entries):
      if entries.size == 1
        pair = entries.entries.first or ("error", Json.Null)
        encoded_json_response(status, Json.Object({"error": Json.String(pair.0), "detail": pair.1}))
      else
        encoded_json_response(status, Json.Object({"error": err_json}))
      end
    Json.Null | Json.Boolean(_) | Json.Number(_) | Json.Array(_): encoded_json_response(
      status,
      Json.Object({"error": err_json})
    )
  end
end

fn not_found_response() : Response
  encoded_json_response(404, Json.Object({"error": Json.String("not_found")}))
end

fn method_not_allowed_response() : Response
  encoded_json_response(405, Json.Object({"error": Json.String("method_not_allowed")}))
end

fn sqlite_open_error_response(err: SqliteError) : Response
  encoded_json_response(
    500,
    Json.Object({"error": Json.String("database_error"), "reason": Json.String("#{err}")})
  )
end

fn cors_preflight(origin: Text) : Response
  Response(
    status: 204,
    headers: [
      ("Access-Control-Allow-Origin", origin),
      ("Access-Control-Allow-Methods", "GET, POST, PUT, PATCH, DELETE, OPTIONS"),
      ("Access-Control-Allow-Headers", "Authorization, Content-Type")
    ],
    body: "".bytes,
    effects: []
  )
end

fn apply_cors(res: Response, origin: Text) : Response
  return res if origin.empty?
  with_header(res, "Access-Control-Allow-Origin", origin)
end

## Interactive HTML OpenAPI explorer served at `GET /docs`.
fn openapi_docs_html(title: Text) : Response
  page = """
    <!doctype html>
    <html lang="en">
    <head>
      <meta charset="utf-8">
      <meta name="viewport" content="width=device-width, initial-scale=1">
      <title>#{title} — OpenAPI</title>
      <style>
        body { font-family: system-ui, sans-serif; max-width: 920px; margin: 2rem auto; padding: 0 1rem; color: #111; }
        pre { background: #f6f8fa; padding: 1rem; border-radius: 8px; overflow-x: auto; }
      </style>
    </head>
    <body>
      <h1>#{title} API</h1>
      <p>OpenAPI 3.1 specification: <a href="/openapi.json"><code>/openapi.json</code></a></p>
      <pre id="spec">Loading /openapi.json...</pre>
      <script>
        fetch('/openapi.json').then(r => r.text()).then(t => { document.getElementById('spec').textContent = t; });
      </script>
    </body>
    </html>
    """
  html_response(200, page)
end

fn static_mime_type(rel_path: Text) : Text
  low = rel_path.ascii_lowercase
  return "application/manifest+json" if low.ends_with?(".webmanifest")
  return "text/javascript; charset=utf-8" if low.ends_with?(".mjs") or low.ends_with?(".js")
  return "text/css; charset=utf-8" if low.ends_with?(".css")
  return "text/html; charset=utf-8" if low.ends_with?(".html")
  return "application/json" if low.ends_with?(".json") or low.ends_with?(".map")
  return "image/svg+xml" if low.ends_with?(".svg")
  return "image/png" if low.ends_with?(".png")
  return "image/jpeg" if low.ends_with?(".jpeg") or low.ends_with?(".jpg")
  return "image/webp" if low.ends_with?(".webp")
  return "image/x-icon" if low.ends_with?(".ico")
  return "font/woff2" if low.ends_with?(".woff2")
  return "font/woff" if low.ends_with?(".woff")
  return "text/plain; charset=utf-8" if low.ends_with?(".txt")
  "application/octet-stream"
end

fn is_fingerprint_token?(tok: Text) : Bool
  len = tok.byte_count
  return false if len < 8 or len > 64
  var has_digit = false
  var has_alpha = false
  for ch in tok.chars
    if ch.ascii_digit?
      has_digit = true
    else if ch.ascii_letter?
      has_alpha = true
    else if ch != '_'
      return false
    end
  end
  has_digit and has_alpha
end

fn static_fingerprinted?(rel_path: Text) : Bool
  segs = rel_path.split("/")
  leaf = segs.last or rel_path
  dot_parts = leaf.split(".")
  return false if dot_parts.size < 2
  if dot_parts.size >= 3
    mid = dot_parts.get(dot_parts.size - 2) or ""
    return true if is_fingerprint_token?(mid)
  end
  stem = dot_parts.take(dot_parts.size - 1).join(".")
  dash_parts = stem.split("-")
  if dash_parts.size >= 2
    last_tok = dash_parts.last or ""
    return true if is_fingerprint_token?(last_tok)
  end
  false
end

fn static_etag_bytes(content: Bytes) : Text
  var h = 2166136261
  n = content.size
  var i = 0
  while i < n
    b = (content.get(i) or 0).to_int
    h = (h.bit_xor(b)).wrapping_mul(16777619)
    i += 1
  end
  tag_num = if h < 0: -(h.wrapping_add(1)) else: h
  "\"#{n}-#{tag_num}\""
end

fn etag_matches?(inm_values: List(Text), etag: Text) : Bool
  for raw in inm_values
    for item in raw.split(",")
      cand = item.trim
      return true if cand == "*"
      stripped = cand.drop_prefix("W/") or cand
      return true if stripped == etag
    end
  end
  false
end

fn valid_static_subpath?(sub: Text) : Bool
  return false if sub.empty? or sub.starts_with?("/") or sub.ends_with?("/")
  return false if sub.contains?("\\") or sub.contains?("\u{0}")
  for seg in sub.split("/")
    return false if seg.empty? or seg == "." or seg == ".."
  end
  true
end

## Serves a static asset from `ReadFiles` for `ApiTest.send`, returning `None` when `req.path` is outside `prefix`.
fn serve_static_fake(req: Request, prefix: Text, rel_dir: Text, files: ReadFiles) : Option(Response)
  matched_sub = if req.path == prefix
    Some("")
  else if prefix == "/"
    req.path.drop_prefix("/")
  else
    req.path.drop_prefix("#{prefix}/")
  end
  raw_sub = try matched_sub
  if req.method != "GET" and req.method != "HEAD"
    return Some(method_not_allowed_response())
  end
  return Some(not_found_response()) if raw_sub.empty? or raw_sub.ends_with?("/")
  decoded_sub = case percent_decode(raw_sub, false)
    Some(s): s
    None: return Some(not_found_response())
  end
  return Some(not_found_response()) if not valid_static_subpath?(decoded_sub)
  full_path = if rel_dir.empty? or rel_dir == ".": decoded_sub else: "#{rel_dir}/#{decoded_sub}"
  content = case files.read_bytes(full_path)
    Ok(b): b
    Error(_): return Some(not_found_response())
  end
  etag = static_etag_bytes(content)
  cache_ctl = if static_fingerprinted?(decoded_sub)
    "public, max-age=31536000, immutable"
  else
    "public, max-age=0, must-revalidate"
  end
  if etag_matches?(headers_named(req, "If-None-Match"), etag)
    return Some(
      Response(
        status: 304,
        headers: [
          ("ETag", etag),
          ("Cache-Control", cache_ctl),
          ("X-Content-Type-Options", "nosniff")
        ],
        body: "".bytes,
        effects: []
      )
    )
  end
  mime = static_mime_type(decoded_sub)
  out_body = if req.method == "HEAD": "".bytes else: content
  Some(
    Response(
      status: 200,
      headers: [
        ("Content-Type", mime),
        ("ETag", etag),
        ("Cache-Control", cache_ctl),
        ("X-Content-Type-Options", "nosniff")
      ],
      body: out_body,
      effects: []
    )
  )
end

## Encodes a JSON job payload for `ApiTest.run_job`.
fn encode_job_payload(payload: Json) : Text
  payload.to_text
end

## Encodes a JSON job payload as UTF-8 bytes for `%api.job`.
fn encode_job_payload_bytes(payload: Json) : Bytes
  payload.to_text.bytes
end

## Parses a JSON job payload, defaulting `""` to `Json.Null`.
fn parse_job_payload(raw: Text) : Result(Json, Text)
  return Ok(Json.Null) if raw.empty?
  case Json.parse(raw)
    Ok(j): Ok(j)
    Error(_): Error("invalid job payload JSON")
  end
end

## Parses a UTF-8 JSON job payload from raw bytes, defaulting empty bytes to `Json.Null`.
fn parse_job_payload_bytes(raw: Bytes) : Result(Json, Text)
  return Ok(Json.Null) if raw.size == 0
  txt = case raw.decode_utf8
    Some(s): s
    None: return Error("job payload is not valid UTF-8")
  end
  parse_job_payload(txt)
end

## Formats a `Json.JsonDecodeError` on a typed job payload as `Error(reason)`.
fn job_decode_error(err: Json.JsonDecodeError) : Result(Unit, Text)
  case err
    Json.NotUtf8: Error("job payload is not valid UTF-8")
    Json.Syntax(pe): Error("invalid job payload JSON: #{pe}")
    Json.Mismatch(path: ptr, message: reason):
      where_at = if ptr.empty?: "" else: " at #{ptr}"
      Error("invalid job payload#{where_at}: #{reason}")
  end
end

## Formats an unknown background job error for `%api.job`.
fn unknown_job_error(name: Text) : Result(Unit, Text)
  Error("unknown job: #{name}")
end

## Names the job that failed at start for `ApiTest`.
fn start_error(name: Text, reason: Text) : Result(Unit, Text)
  Error("job #{name} failed at start: #{reason}")
end

## Answers every `ApiTest` request once a job has failed at start.
fn start_failed(reason: Text) : Response
  text_response(500, reason)
end

## Formats a SQLite open failure during `%api.job` execution.
fn sqlite_job_error(err: SqliteError) : Result(Unit, Text)
  Error("sqlite open failed: #{err}")
end

enum McpParsed
  McpReply(res: Response)
  McpCall(id: Json, tool_name: Text, arguments: Json)
end

fn mcp_accepts_json?(req: Request) : Bool
  accepts = req.headers.filter(fn(h) h.0.ascii_lowercase == "accept" end).map(fn(h) h.1 end)
  return true if accepts.empty?
  var non_empty = false
  for raw in accepts
    trimmed_raw = raw.trim
    if trimmed_raw.empty?
      continue
    end
    non_empty = true
    for part in trimmed_raw.split(",")
      media = (part.split(";").first or "").trim.ascii_lowercase
      if media == "application/json" or media == "application/*" or media == "*/*"
        return true
      end
    end
  end
  not non_empty
end

fn mcp_protocol_supported?(ver: Text) : Bool
  ver == "2025-06-18" or ver == "2025-03-26" or ver == "2024-11-05"
end

fn mcp_error_response(id_json: Json, code: Int, message: Text) : Response
  encoded_json_response(
    200,
    Json.Object({
      "jsonrpc": Json.String("2.0"),
      "id": id_json,
      "error": Json.Object({"code": Json.int(code), "message": Json.String(message)})
    })
  )
end

fn mcp_bad_request(status: Int, code: Int, message: Text) : Response
  encoded_json_response(
    status,
    Json.Object({
      "jsonrpc": Json.String("2.0"),
      "id": Json.Null,
      "error": Json.Object({"code": Json.int(code), "message": Json.String(message)})
    })
  )
end

fn mcp_parse_request(req: Request, server_name: Text, tools_json: Json) : McpParsed
  if req.method == "GET"
    return McpReply(
      res: encoded_json_response(405, Json.Object({"error": Json.String("method_not_allowed")}))
        .with_header("Allow", "POST, DELETE")
    )
  end
  if req.method == "DELETE"
    delete_res = case req.header("Mcp-Session-Id")
      Some(sid) if not sid.trim.empty?: Response(
        status: 200,
        headers: [("X-Mo-Mcp-Session", "close"), ("X-Mo-Mcp-Session-Id", sid.trim)],
        body: "".bytes,
        effects: []
      )
      Some(_) | None: encoded_json_response(
        400,
        Json.Object({"error": Json.String("missing_mcp_session_id")})
      )
    end
    return McpReply(res: delete_res)
  end
  if req.method != "POST"
    return McpReply(
      res: encoded_json_response(405, Json.Object({"error": Json.String("method_not_allowed")}))
        .with_header("Allow", "POST, DELETE")
    )
  end
  if req.body.size > 10485760
    return McpReply(
      res: encoded_json_response(413, Json.Object({"error": Json.String("payload_too_large")}))
    )
  end
  if not mcp_accepts_json?(req)
    return McpReply(
      res: encoded_json_response(406, Json.Object({"error": Json.String("not_acceptable")}))
    )
  end
  body_text = case req.body.decode_utf8
    Some(s): s
    None: return McpReply(res: mcp_bad_request(400, -32700, "request body is not valid UTF-8"))
  end
  parsed = case Json.parse(body_text)
    Ok(j): j
    Error(_): return McpReply(res: mcp_bad_request(400, -32700, "parse error"))
  end
  obj = case parsed
    Json.Object(m): m
    Json.Null | Json.Boolean(_) | Json.Number(_) | Json.String(_) | Json.Array(_): return McpReply(
      res: mcp_bad_request(400, -32600, "invalid JSON-RPC request")
    )
  end
  if obj.get("jsonrpc") != Some(Json.String("2.0"))
    return McpReply(res: mcp_bad_request(400, -32600, "jsonrpc must be \"2.0\""))
  end
  method = case obj.get("method")
    Some(Json.String(m)) if not m.empty?: m
    Some(_) | None: return McpReply(
      res: mcp_bad_request(400, -32600, "method must be a non-empty string")
    )
  end
  req_id = case obj.get("id")
    None:
      case req.header("MCP-Protocol-Version")
        Some(pv) if not mcp_protocol_supported?(pv.trim): return McpReply(
          res: encoded_json_response(
            400,
            Json.Object({"error": Json.String("unsupported_protocol_version")})
          )
        )
        Some(_) | None: Unit
      end
      return McpReply(res: Response(status: 202, headers: [], body: "".bytes, effects: []))
    Some(Json.String(s)): Json.String(s)
    Some(Json.Number(n)): Json.Number(n)
    Some(Json.Null) | Some(Json.Boolean(_)) | Some(Json.Array(_)) | Some(Json.Object(_)): return McpReply(
      res: mcp_bad_request(400, -32600, "request id must be a string or number")
    )
  end
  if method != "initialize"
    case req.header("MCP-Protocol-Version")
      Some(pv) if not mcp_protocol_supported?(pv.trim): return McpReply(
        res: encoded_json_response(
          400,
          Json.Object({"error": Json.String("unsupported_protocol_version")})
        )
      )
      Some(_) | None: Unit
    end
  end
  if method == "initialize"
    body = Json.Object({
      "jsonrpc": Json.String("2.0"),
      "id": req_id,
      "result": Json.Object({
        "protocolVersion": Json.String("2025-06-18"),
        "capabilities": Json.Object({"tools": Json.Object({})}),
        "serverInfo": Json.Object({
          "name": Json.String(server_name),
          "version": Json.String("0.1.0")
        })
      })
    })
    return McpReply(
      res: encoded_json_response(200, body).with_header("MCP-Protocol-Version", "2025-06-18")
        .with_header("X-Mo-Mcp-Session", "open")
    )
  end
  if method == "ping"
    return McpReply(
      res: encoded_json_response(
        200,
        Json.Object({"jsonrpc": Json.String("2.0"), "id": req_id, "result": Json.Object({})})
      )
    )
  end
  if method == "tools/list"
    return McpReply(
      res: encoded_json_response(
        200,
        Json.Object({
          "jsonrpc": Json.String("2.0"),
          "id": req_id,
          "result": Json.Object({"tools": tools_json})
        })
      )
    )
  end
  if method == "tools/call"
    pobj = case obj.get("params")
      Some(Json.Object(m)): m
      Some(_) | None: return McpReply(
        res: mcp_error_response(req_id, -32602, "tools/call requires params object")
      )
    end
    tname = case pobj.get("name")
      Some(Json.String(n)) if not n.empty?: n
      Some(_) | None: return McpReply(
        res: mcp_error_response(req_id, -32602, "tools/call requires tool name")
      )
    end
    args_json = case pobj.get("arguments")
      None: Json.Object({})
      Some(Json.Object(am)): Json.Object(am)
      Some(_): return McpReply(
        res: mcp_error_response(req_id, -32602, "tools/call arguments must be a JSON object")
      )
    end
    return McpCall(id: req_id, tool_name: tname, arguments: args_json)
  end
  McpReply(res: mcp_error_response(req_id, -32601, "method not found: #{method}"))
end

fn mcp_unknown_argument(args: Json, allowed: List(Text)) : Option(Text)
  case args
    Json.Object(m):
      for kv in m.entries
        return Some(kv.0) if not allowed.contains?(kv.0)
      end
      None
    Json.Null | Json.Boolean(_) | Json.Number(_) | Json.String(_) | Json.Array(_): None
  end
end

fn mcp_object_get_required(args: Json, name: Text) : Result(Json, Text)
  case args.get(name)
    Some(v): Ok(v)
    None: Error("missing required argument: #{name}")
  end
end

fn mcp_object_get_optional(args: Json, name: Text) : Json
  case args.get(name)
    Some(v): v
    None: Json.Null
  end
end

fn mcp_missing_arg_response(id_json: Json, msg: Text) : Response
  mcp_error_response(id_json, -32602, msg)
end

fn mcp_unknown_tool_response(id_json: Json, tool_name: Text) : Response
  mcp_error_response(id_json, -32602, "unknown tool: #{tool_name}")
end

fn mcp_unknown_arg_response(id_json: Json, key: Text) : Response
  mcp_error_response(id_json, -32602, "unknown argument: #{key}")
end

fn mcp_decode_error(id_json: Json, param_name: Text, err: Json.JsonDecodeError) : Response
  reason = case err
    Json.NotUtf8: "not valid UTF-8"
    Json.Syntax(pe): "#{pe}"
    Json.Mismatch(path: ptr, message: msg): if ptr.empty?: msg else: "#{ptr}: #{msg}"
  end
  mcp_error_response(id_json, -32602, "invalid argument #{param_name}: #{reason}")
end

fn mcp_tool_ok(id_json: Json, structured: Option(Json), fallback_text: Text) : Response
  result_obj = case structured
    Some(sc):
      txt = if fallback_text.empty?: sc.to_text else: fallback_text
      Json.Object({
        "content": Json.Array([Json.Object({"type": Json.String("text"), "text": Json.String(txt)})]),
        "structuredContent": sc
      })
    None:
      txt = if fallback_text.empty?: "ok" else: fallback_text
      Json.Object({
        "content": Json.Array([Json.Object({"type": Json.String("text"), "text": Json.String(txt)})])
      })
  end
  encoded_json_response(
    200,
    Json.Object({"jsonrpc": Json.String("2.0"), "id": id_json, "result": result_obj})
  )
end

fn mcp_tool_err(id_json: Json, err_json: Json) : Response
  txt = case err_json
    Json.String(s): s
    Json.Null | Json.Boolean(_) | Json.Number(_) | Json.Array(_) | Json.Object(_): err_json.to_text
  end
  result_obj = Json.Object({
    "content": Json.Array([Json.Object({"type": Json.String("text"), "text": Json.String(txt)})]),
    "structuredContent": Json.Object({"error": err_json}),
    "isError": Json.Boolean(true)
  })
  encoded_json_response(
    200,
    Json.Object({"jsonrpc": Json.String("2.0"), "id": id_json, "result": result_obj})
  )
end

fn mcp_actor_down(id_json: Json, err: SimulationError) : Response
  mcp_tool_err(id_json, Json.String("#{err}"))
end

fn make_mcp_init_request(path: Text) : Request
  body = Json.Object({
    "jsonrpc": Json.String("2.0"),
    "id": Json.int(1),
    "method": Json.String("initialize"),
    "params": Json.Object({
      "protocolVersion": Json.String("2025-06-18"),
      "capabilities": Json.Object({}),
      "clientInfo": Json.Object({"name": Json.String("ApiTest"), "version": Json.String("0.1.0")})
    })
  })
  post(path).with_header("Accept", "application/json, text/event-stream").with_header(
    "MCP-Protocol-Version",
    "2025-06-18"
  ).with_json(body)
end

fn make_mcp_call_request(init_res: Response, path: Text, tool_name: Text, args: Json) : Request
  body = Json.Object({
    "jsonrpc": Json.String("2.0"),
    "id": Json.int(2),
    "method": Json.String("tools/call"),
    "params": Json.Object({"name": Json.String(tool_name), "arguments": args})
  })
  var req = post(path).with_header("Accept", "application/json, text/event-stream").with_header(
    "MCP-Protocol-Version",
    "2025-06-18"
  )
  case init_res.header("Mcp-Session-Id")
    Some(sid) if not sid.trim.empty?: req = req.with_header("Mcp-Session-Id", sid.trim)
    Some(_) | None: Unit
  end
  req.with_json(body)
end

test "request and response builders, path matching and validation helpers"
  req = post("/users?dry_run=true").with_bearer("tok123").with_json({"name": "Ada"})
  assert req.method == "POST"
  assert req.path == "/users"
  assert req.query_param("dry_run") == Some("true")
  assert req.bearer_token == Some("tok123")
  assert req.header("content-type") == Some("application/json")
  assert req.text == Some("{\"name\":\"Ada\"}")

  multi_req = get("/items").add_header("Cookie", "a=1").add_header("cookie", "b=2")
  assert multi_req.headers_named("COOKIE") == ["a=1", "b=2"]

  assert match_path("/users/:id/items/:slug", "/users/99/items/my%20item") ==
    Some(["99", "my item"])
  assert parse_path_int("99", "id") == Ok(99)
  assert parse_path_int("bad", "id") is Error(bad_id)
  assert bad_id.status == 422
  assert optional_query_bool(req, "dry_run") == Ok(Some(true))
  assert optional_query_int(req, "missing") == Ok(None)

  res = json_response(201, {"id": 1}).add_header("Set-Cookie", "sid=1; HttpOnly").add_header(
    "Set-Cookie",
    "csrf=2; SameSite=Lax"
  )
  assert res.ok?
  assert res.status == 201
  assert res.header("Content-Type") == Some("application/json")
  assert res.headers_named("set-cookie") == ["sid=1; HttpOnly", "csrf=2; SameSite=Lax"]
  assert res.text == "{\"id\":1}"

  r303 = redirect_see_other("/bills")
  assert r303.status == 303
  assert r303.header("Location") == Some("/bills")
  r307 = redirect_with(307, "/login")
  assert r307.status == 307
  assert r307.header("Location") == Some("/login")

  sse = sse_response([(Some("token"), "hello"), (None, "done")])
  assert sse.status == 200
  assert sse.text == "event: token\ndata: hello\n\ndata: done\n\n"

  live_sse = sse_stream_with(
    ["claims\r\n", " page:1 ", "claims", ""],
    Some(" 7\n"),
    Some(3000),
    [(Some("ready\r\n"), "{\"ok\":true}")]
  )
  assert live_sse.status == 200
  assert live_sse.header("Content-Type") == Some("text/event-stream; charset=utf-8")
  assert live_sse.header("X-Accel-Buffering") == Some("no")
  assert live_sse.sse_subscribe_topics == ["claims", "page:1"]
  assert live_sse.text == "retry: 3000\n\nevent: ready\ndata: {\"ok\":true}\n\n"

  socket = websocket(["room\r\n", "room"], " /say\n")
  assert socket.status == 101
  assert socket.headers == []
  assert socket.effects == [
    WebSocketUpgrade(topics: ["room"], to: "/say", on_connect: None, on_close: None)
  ]
  assert socket.sse_subscribe_topics == ["room"]
  assert websocket([], "/say").sse_subscribe_topics == []

  ws_hooks = websocket_with(["room"], "/say", Some(" /joined "), None).with_ws_close(" /left ")
  assert ws_hooks.effects == [
    WebSocketUpgrade(
      topics: ["room"],
      to: "/say",
      on_connect: Some("/joined"),
      on_close: Some("/left")
    )
  ]

  job_res = no_content().with_job("bytes.job", "raw".bytes).with_job_json(
    "json.job",
    Json.Object({"ok": Json.Boolean(true)})
  )
  assert job_res.spawned_jobs == [("bytes.job", "raw".bytes), ("json.job", "{\"ok\":true}".bytes)]
  assert job_res.effects == [
    SpawnJob(name: "bytes.job", payload: "raw".bytes),
    SpawnJob(name: "json.job", payload: "{\"ok\":true}".bytes)
  ]

  ev_res = json_response(200, {"saved": true}).with_sse_publish_json(
    "page:1\n",
    "blocks\r",
    Json.Object({"v": Json.int(2)})
  ).with_sse_publish("claims", None, "line1\nline2")
  published = ev_res.sse_published_events
  assert published.size == 2
  assert published.get(0) ==
    Some(SsePublish(topic: "page:1", event: Some("blocks"), data: "{\"v\":2}"))
  assert published.get(1) == Some(SsePublish(topic: "claims", event: None, data: "line1\nline2"))

  relay_in = SseRelay(
    method: "POST",
    url: "https://api.openai.com/v1/chat/completions",
    headers: [("Authorization", "Bearer sk-test"), ("Content-Type", "application/json")],
    body: "{\"model\":\"gpt-4o-mini\",\"stream\":true}",
    mode: "openai_sse",
    idle_timeout_ms: 45000,
    token_event: Some("ai.token"),
    done_event: Some("ai.done"),
    done_data: Some("{\"model\":\"gpt-4o-mini\"}"),
    error_event: Some("ai.error")
  )
  fake_net = Network.fake({})
  relay_res = sse_relay_stream(fake_net, [(Some("ai.citation"), "{\"page_id\":\"p1\"}")], relay_in)
  assert relay_res.status == 200
  assert relay_res.header("Content-Type") == Some("text/event-stream; charset=utf-8")
  assert relay_res.text == "event: ai.citation\ndata: {\"page_id\":\"p1\"}\n\n"
  assert relay_res.sse_relay_spec == Some(relay_in)

  narrow_net = fake_net.allow_hosts(["example.org:443"])
  denied_res = sse_relay_stream(narrow_net, [], relay_in)
  previous = relay_res.add_header("x-mO-sSe-ReLaY", "duplicate")
  replaced = with_sse_relay(previous, narrow_net, relay_in)
  assert replaced.header("X-Mo-Sse-Relay") == None
  assert replaced.text == "#{relay_res.text}#{denied_res.text}"
  assert denied_res.status == 200
  assert denied_res.sse_relay_spec == None
  assert denied_res.text == "event: ai.error\ndata: {\"error\":\"upstream_connect_failed\"}\n\n"

  tools_schema = Json.Array([Json.Object({"name": Json.String("ping")})])
  bad_get = get("/mcp")
  case mcp_parse_request(bad_get, "Demo", tools_schema)
    McpReply(res: r):
      assert r.status == 405
      assert r.header("Allow") == Some("POST, DELETE")
    McpCall(id: _, tool_name: _, arguments: _): assert false
  end

  init_req = make_mcp_init_request("/mcp")
  case mcp_parse_request(init_req, "Demo", tools_schema)
    McpReply(res: r):
      assert r.status == 200
      assert r.header("MCP-Protocol-Version") == Some("2025-06-18")
      assert r.header("X-Mo-Mcp-Session") == Some("open")
      case mcp_parse_request(
        make_mcp_call_request(
          r.with_header("Mcp-Session-Id", "sess-1"),
          "/mcp",
          "ping",
          Json.Object({"x": Json.int(1)})
        ),
        "Demo",
        tools_schema
      )
        McpCall(id: _, tool_name: tname, arguments: args_obj):
          assert tname == "ping"
          assert mcp_unknown_argument(args_obj, ["x"]) == None
          assert mcp_unknown_argument(args_obj, []) == Some("x")
          assert mcp_object_get_required(args_obj, "x") == Ok(Json.int(1))
          assert mcp_object_get_optional(args_obj, "missing") == Json.Null
        McpReply(res: _): assert false
      end
    McpCall(id: _, tool_name: _, arguments: _): assert false
  end
end
