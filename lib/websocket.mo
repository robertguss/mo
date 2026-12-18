module Websocket
expose Socket,
Message(..),
WebSocketError(..),
connect,
with_headers,
send_text,
send_bytes,
ping,
next,
close
use Url

struct Socket
  connection: Connection
  buffered: Bytes
end

enum Message
  TextMessage(body: Text)
  BytesMessage(body: Bytes)
  Closed(code: Int)
end

enum WebSocketError
  BadUrl(url: Text)
  BadHandshake(reason: Text)
  InvalidFrame
  Protocol(code: Int)
  Transport(error: NetworkError)
end

fn connect(network: Network, url: Text, within: Duration) : Result(Socket, WebSocketError)
  with_headers(network, url, [], within)
end

fn with_headers(network: Network, url: Text, headers: List((Text, Text)), within: Duration) : Result(
  Socket,
  WebSocketError
)
  address = try Url.parse(url).to_result(BadUrl(url: url))
  scheme = Url.scheme(address)
  return Error(BadUrl(url: url)) if not ["ws", "wss"].contains?(scheme)
  return Error(BadUrl(url: url)) if Url.fragment(address).some? or Url.userinfo(address).some?
  host = try Url.host(address).and_then(fn(host) Url.percent_decode(host) end).to_result(
    BadUrl(url: url)
  )
  authority = try Url.authority(address).to_result(BadUrl(url: url))
  port = if Url.port_text(address).some?
    try Url.port(address).to_result(BadUrl(url: url))
  else
    if scheme == "wss": 443 else: 80
  end
  return Error(BadUrl(url: url)) if port < 1 or port > 65535 or host.empty?
  return Error(BadHandshake(reason: "invalid header")) if not headers.all?(
    fn(h) allowed?(h.0, h.1) end
  )
  opened = if scheme == "wss"
    network.connect_secure(host, port, within)
  else
    network.connect(host, port, within)
  end
  conn = try opened.map_error(fn(error) Transport(error: error) end)
  ws_key = conn.ws_handshake_key
  key = ws_key.key
  accept = ws_key.accept
  path = Url.path(address)
  target = if path.empty?: "/" else: path
  query = Url.query(address).map(fn(query) "?#{query}" end) or ""
  raw = [
    "GET #{target}#{query} HTTP/1.1",
    "Host: #{authority}",
    "Upgrade: websocket",
    "Connection: Upgrade",
    "Sec-WebSocket-Key: #{key}",
    "Sec-WebSocket-Version: 13"
  ].concat(headers.map(fn(header) "#{header.0}: #{header.1}" end)).join("\r\n")
  try conn.send("#{raw}\r\n\r\n".bytes).map_error(fn(error) Transport(error: error) end)
  buffered = try handshake(conn, accept)
  try conn.set_timeouts(within, None).map_error(fn(error) Transport(error: error) end)
  Ok(Socket(connection: conn, buffered: buffered))
end

fn allowed?(name: Text, value: Text) : Bool
  promise "allowed headers never permit reserved handshake names or CRLF control characters"
    not result or (
      not name.empty? and
        not name.ascii_lowercase.starts_with?("sec-websocket-") and
        not value.contains?("\r") and
        not value.contains?("\n")
    )
  end

  lower = name.ascii_lowercase
  if name.empty? or
    ["host", "connection", "upgrade", "transfer-encoding", "content-length"].contains?(lower)
    return false
  end
  return false if lower.starts_with?("sec-websocket-")
  name.chars.all?(fn(c)
    ('a' <= c and c <= 'z') or ('A' <= c and c <= 'Z') or ('0' <= c and c <= '9') or
      "!#$%&'*+-.^_\u{60}|~".chars.contains?(c)
  end) and
    value.chars.all?(fn(c) c.code >= 32 and c.code != 127 end)
end

fn rejects_reserved_and_crlf_headers(suffix: Text, value: Text) : Bool
  promise "reserved Sec-WebSocket headers and CRLF-injected values are always rejected"
    result
  end

  not allowed?("Sec-WebSocket-#{suffix}", value) and
    not allowed?("X-Custom", "#{value}\r\nInjected: 1") and
    not allowed?("Host", value)
end

fn handshake(conn: Connection, accept: Text) : Result(Bytes, WebSocketError)
  var wire = "".bytes
  marker = "\r\n\r\n".bytes
  var search = 0
  while true
    if wire.find(marker, search) is Some(at)
      return Error(BadHandshake(reason: "header exceeds 64 KiB")) if at > 65536
      head = try wire.slice(0, at).decode_utf8.to_result(BadHandshake(reason: "header isn't text"))
      lines = head.split("\r\n")
      code = (lines.first or "").split(" ").drop(1).first or ""
      return Error(BadHandshake(reason: "expected status 101")) if code != "101"
      parsed = lines.drop(1).filter_map(fn(line) line.split_once(":") end)
      return Error(BadHandshake(reason: "malformed header")) if parsed.size != lines.size - 1
      fields = parsed.map(fn(h) (h.0.ascii_lowercase, h.1.trim) end)
      upgrades = fields.filter(fn(h) h.0 == "upgrade" end)
      connections = fields.filter(fn(h) h.0 == "connection" end)
      accepts = fields.filter(fn(h) h.0 == "sec-websocket-accept" end)
      if accepts != [("sec-websocket-accept", accept)] or
        not token?(upgrades, "websocket") or
        not token?(connections, "upgrade") or
        fields.any?(fn(h) ["sec-websocket-extensions", "sec-websocket-protocol"].contains?(h.0) end)
        return Error(BadHandshake(reason: "invalid upgrade response"))
      end
      return Ok(wire.slice(at + 4, wire.size))
    end
    return Error(BadHandshake(reason: "header exceeds 64 KiB")) if wire.size > 65539
    search = (wire.size - 3).max(0)
    chunk = try conn.receive(65536).map_error(fn(error) Transport(error: error) end)
    return Error(BadHandshake(reason: "connection closed during handshake")) if chunk.empty?
    wire = wire.concat(chunk)
  end
  Error(BadHandshake(reason: "upgrade did not complete"))
end

fn token?(fields: List((Text, Text)), token: Text) : Bool
  fields.any?(fn(h)
    h.1.ascii_lowercase.split(",").any?(fn(item) item.trim == token end)
  end)
end

fn send_frame(socket: Socket, frame: Connection.WsFrame) : Result(Unit, WebSocketError)
  wire = try socket.connection.ws_encode_frame(frame).map_error(fn(_) InvalidFrame end)
  socket.connection.send(wire).map_error(fn(error) Transport(error: error) end)
end

fn send_text(socket: Socket, text: Text) : Result(Unit, WebSocketError)
  send_frame(socket, Connection.WsText(text.bytes))
end

fn send_bytes(socket: Socket, bytes: Bytes) : Result(Unit, WebSocketError)
  send_frame(socket, Connection.WsBinary(bytes))
end

fn ping(socket: Socket, bytes: Bytes) : Result(Unit, WebSocketError)
  send_frame(socket, Connection.WsPing(bytes))
end

fn valid_close_code?(code: Int) : Bool
  promise "valid close codes obey RFC 6455 status ranges"
    not result or (
      code >= 1000 and
        code < 5000 and
        not [1004, 1005, 1006, 1015].contains?(code) and (code <= 1014 or code >= 3000)
    )
  end

  if code < 1000 or
    code >= 5000 or
    [1004, 1005, 1006, 1015].contains?(code) or (code > 1014 and code < 3000)
    false
  else
    true
  end
end

fn close(socket: Socket, code: Int) : Result(Unit, WebSocketError)
  return Error(InvalidFrame) if not valid_close_code?(code)
  send_frame(
    socket,
    Connection.WsClose(Bytes.from_list([(code / 256).to_byte or 0, (code % 256).to_byte or 0]))
  )
end

fn next(socket: Socket) : Result((Message, Socket), WebSocketError)
  var current = socket
  var pending = socket.buffered
  current.buffered = "".bytes
  while true
    case current.connection.ws_decode_frame(pending)
      None:
        pending = try current.connection.receive(65536).map_error(
          fn(error) Transport(error: error) end
        )
        return Ok((Closed(code: 1006), current)) if pending.empty?
      Some(frame):
        pending = "".bytes
        case frame
          Connection.WsText(payload):
            text = try payload.decode_utf8.to_result(InvalidFrame)
            return Ok((TextMessage(body: text), current))
          Connection.WsBinary(payload): return Ok((BytesMessage(body: payload), current))
          Connection.WsPing(payload): try send_frame(current, Connection.WsPong(payload))
          Connection.WsPong(_): Unit
          Connection.WsClose(payload):
            try send_frame(current, Connection.WsClose(payload))
            return Ok((Closed(code: (payload.u16_be_at(0) or 1000)), current))
          Connection.WsProtocolError(payload):
            case send_frame(current, Connection.WsClose(payload))
              Ok(_): Unit
              Error(_): Unit
            end
            return Error(Protocol(code: payload.u16_be_at(0) or 1002))
        end
    end
  end
  Error(Protocol(code: 1002))
end

test "client handles fragmented text and binary around ping"
  request = "GET /chat HTTP/1.1\r\nHost: example.org\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
  handshake = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n"
  frames = Bytes.from_list([1, 2, 104, 105, 137, 1, 33, 128, 1, 33, 130, 2, 0, 255])
  fake = Network.fake({"example.org:80": {request.bytes: handshake.bytes.concat(frames)}})
  assert connect(fake, "ws://example.org/chat", 1.second) is Ok(socket)
  assert socket.next is Ok((text, following))
  assert text == TextMessage(body: "hi!")
  assert following.send_text("reply") == Ok(Unit)
  assert following.next is Ok((binary, _))
  assert binary == BytesMessage(body: Bytes.from_list([0, 255]))
end
