module Url
expose Url,
parse,
to_text,
resolve,
join,
scheme,
authority,
userinfo,
host,
port,
port_text,
path,
query,
fragment,
with_path,
with_query,
query_param,
query_params,
percent_encode,
percent_decode,
encode_query,
decode_query
use BytesBuilder

struct Url
  scheme: Text
  authority: Option(Authority)
  path: Text
  query: Option(Text)
  fragment: Option(Text)
end

struct Authority
  userinfo: Option(Text)
  host: Text
  literal?: Bool
  port: Option(Text)
end

struct Reference
  scheme: Option(Text)
  authority: Option(Authority)
  path: Text
  query: Option(Text)
  fragment: Option(Text)
end

subdelims = "!$&'()*+,;="

fn round_trip_http_url(port: Int, segment: List(Char), qval: List(Char)) : Option(Url)
  promise "any constructed HTTP URL parses and formats back to an identical URL"
    case result
      None: false
      Some(url): parse(url.to_text) == Some(url)
    end
  end

  rem = port % 65535
  p = (if rem < 0: -rem else: rem) + 1
  seg = percent_encode(Text.from_chars(segment))
  q = encode_query([("k", Text.from_chars(qval))])
  parse("https://example.org:#{p}/#{seg}?#{q}")
end

fn parse(text: Text) : Option(Url)
  ref = try reference(text)
  checked_scheme = try ref.scheme
  Some(
    Url(
      scheme: checked_scheme,
      authority: ref.authority,
      path: ref.path,
      query: ref.query,
      fragment: ref.fragment
    )
  )
end

fn scheme(url: Url) : Text
  url.scheme
end

fn authority(url: Url) : Option(Text)
  url.authority.map(render_authority)
end

fn userinfo(url: Url) : Option(Text)
  url.authority.and_then(fn(a) a.userinfo end)
end

fn host(url: Url) : Option(Text)
  url.authority.map(fn(a) a.host end)
end

fn port_text(url: Url) : Option(Text)
  url.authority.and_then(fn(a) a.port end)
end

fn port(url: Url) : Option(Int)
  (try port_text(url)).to_int
end

fn path(url: Url) : Text
  url.path
end

fn query(url: Url) : Option(Text)
  url.query
end

fn fragment(url: Url) : Option(Text)
  url.fragment
end

fn to_text(url: Url) : Text
  host = authority(url).map(fn(a) "//#{a}" end) or ""
  query = url.query.map(fn(q) "?#{q}" end) or ""
  fragment = url.fragment.map(fn(f) "##{f}" end) or ""
  "#{url.scheme}:#{host}#{url.path}#{query}#{fragment}"
end

fn render_authority(parts: Authority) : Text
  name = if parts.literal?: "[#{parts.host}]" else: parts.host
  user = parts.userinfo.map(fn(u) "#{u}@" end) or ""
  port = parts.port.map(fn(p) ":#{p}" end) or ""
  "#{user}#{name}#{port}"
end

fn with_path(url: Url, path: Text) : Option(Url)
  return None if not component?(path, "#{subdelims}:@/")
  if url.authority.some?
    return None if not path.empty? and not path.starts_with?("/")
  else
    return None if path.starts_with?("//")
  end
  var next = url
  next.path = path
  Some(next)
end

fn with_query(url: Url, query: Option(Text)) : Option(Url)
  return None if not (query.map(fn(q) component?(q, "#{subdelims}:@/?") end) or true)
  var next = url
  next.query = query
  Some(next)
end

fn resolve(base: Url, text: Text) : Option(Url)
  ref = try reference(text)
  if ref.scheme is Some(next_scheme)
    return Some(
      Url(
        scheme: next_scheme,
        authority: ref.authority,
        path: normalized_path(ref.path),
        query: ref.query,
        fragment: ref.fragment
      )
    )
  end
  var next = base
  next.fragment = ref.fragment
  if ref.authority.some?
    next.authority = ref.authority
    next.path = normalized_path(ref.path)
    next.query = ref.query
  else if not ref.path.empty?
    merged = if ref.path.starts_with?("/"): ref.path else: merge_path(base, ref.path)
    next.path = normalized_path(merged)
    next.query = ref.query
  else if ref.query.some?
    next.query = ref.query
  end
  Some(next)
end

fn join(base: Url, text: Text) : Option(Url)
  resolve(base, text)
end

fn merge_path(base: Url, suffix: Text) : Text
  if base.authority.some? and base.path.empty?
    return "/#{suffix}"
  end
  case base.path.rsplit_once("/")
    Some((prefix, _)): "#{prefix}/#{suffix}"
    None: suffix
  end
end

fn normalized_path(path: Text) : Text
  var input = path
  var pieces = []
  while not input.empty?
    if input.starts_with?("../")
      input = input.slice(3, input.char_count)
    else if input.starts_with?("./")
      input = input.slice(2, input.char_count)
    else if input.starts_with?("/./")
      input = input.slice(2, input.char_count)
    else if input == "/."
      input = "/"
    else if input.starts_with?("/../") or input == "/.."
      input = if input == "/..": "/" else: input.slice(3, input.char_count)
      pieces = pieces.pop_last.1
    else if input == "." or input == ".."
      input = ""
    else
      remaining = input.drop_prefix("/") or input
      segment = remaining.split_once("/").map(fn(part) part.0 end) or remaining
      length = segment.char_count + (if input.starts_with?("/"): 1 else: 0)
      pieces = pieces.append(input.slice(0, length))
      input = input.slice(length, input.char_count)
    end
  end
  pieces.join("")
end

fn reference(text: Text) : Option(Reference)
  (left, fragment) = separate(text, "#")
  (hier, query) = separate(left, "?")
  return None if not (query.map(fn(q) component?(q, "#{subdelims}:@/?") end) or true)
  return None if not (fragment.map(fn(f) component?(f, "#{subdelims}:@/?") end) or true)
  (scheme, rest) = case hier.split_once(":")
    Some((name, body)) if not name.contains?("/"):
      return None if not scheme?(name)
      (Some(name.ascii_lowercase), body)
    else: (None, hier)
  end
  (authority, path) = case rest.drop_prefix("//")
    Some(tail):
      (name, path) = case tail.split_once("/")
        Some((head, path)): (head, "/#{path}")
        None: (tail, "")
      end
      (Some(try parse_authority(name)), path)
    None: (None, rest)
  end
  return None if not component?(path, "#{subdelims}:@/")
  Some(
    Reference(scheme: scheme, authority: authority, path: path, query: query, fragment: fragment)
  )
end

fn separate(text: Text, separator: Text) : (Text, Option(Text))
  case text.split_once(separator)
    Some((left, right)): (left, Some(right))
    None: (text, None)
  end
end

fn scheme?(name: Text) : Bool
  chars = name.chars
  (chars.first.map(fn(c) c.ascii_letter? end) or false) and
    chars.drop(1).all?(fn(c) c.ascii_letter? or c.ascii_digit? or ['+', '-', '.'].contains?(c) end)
end

fn parse_authority(text: Text) : Option(Authority)
  (user, server) = case text.split_once("@")
    Some((user, host)):
      return None if not component?(user, "#{subdelims}:")
      (Some(user), host)
    None: (None, text)
  end
  if server.starts_with?("[")
    literal = try server.drop_prefix("[")
    (address, suffix) = try literal.split_once("]")
    return None if not ipv6?(address) and not ipvfuture?(address)
    port = if suffix.empty?: None else: Some(try suffix.drop_prefix(":"))
    return None if not (port.map(decimal_digits?) or true)
    return Some(Authority(userinfo: user, host: address, literal?: true, port: port))
  end
  (host, port) = separate(server, ":")
  return None if not component?(host, subdelims) or not (port.map(decimal_digits?) or true)
  Some(Authority(userinfo: user, host: host, literal?: false, port: port))
end

fn decimal_digits?(text: Text) : Bool
  text.chars.all?(fn(c) c.ascii_digit? end)
end

fn ipv4?(text: Text) : Bool
  pieces = text.split(".")
  if pieces.size != 4
    return false
  end
  for piece in pieces
    return false if piece.empty? or piece.byte_count > 3 or not decimal_digits?(piece)
    return false if piece.byte_count > 1 and piece.starts_with?("0")
    return false if (piece.to_int or 256) > 255
  end
  true
end

fn ipv6?(text: Text) : Bool
  (head, tail) = separate(text, "::")
  before = if head.empty?: [] else: head.split(":")
  after = tail.filter(fn(s) not s.empty? end).map(fn(s) s.split(":") end) or []
  var count = 0
  groups = before.concat(after)
  for i in 0..groups.size
    group = groups.get(i) or stop "IPv6 group index"
    if group.contains?(".")
      return false if count >= 7 or not ipv4?(group) or i != groups.size - 1
      return false if tail == Some("")
      count += 2
    else
      return false if group.empty? or group.byte_count > 4
      return false if not group.chars.all?(fn(c) hex?(c) end)
      count += 1
    end
  end
  if tail.some?: count < 8 else: count == 8
end

fn ipvfuture?(text: Text) : Bool
  case text.ascii_lowercase.drop_prefix("v").and_then(fn(rest) rest.split_once(".") end)
    Some((version, body)): not version.empty? and
      version.chars.all?(hex?) and
      not body.empty? and
      body.chars.all?(fn(c) unreserved?(c) or "#{subdelims}:".contains?(c.to_text) end)
    None: false
  end
end

fn unreserved?(c: Char) : Bool
  c.ascii_letter? or c.ascii_digit? or ['-', '.', '_', '~'].contains?(c)
end

fn hex?(c: Char) : Bool
  c.ascii_digit? or (c.ascii_lowercase >= 'a' and c.ascii_lowercase <= 'f')
end

fn component?(text: Text, extra: Text) : Bool
  chars = text.chars
  var i = 0
  while i < chars.size
    c = chars.get(i) or stop "URI character index"
    if c == '%'
      return false if not (chars.get(i + 1).map(hex?) or false)
      return false if not (chars.get(i + 2).map(hex?) or false)
      i += 3
    else
      return false if not unreserved?(c) and not extra.contains?(c.to_text)
      i += 1
    end
  end
  true
end

fn percent_encode(text: Text) : Text
  promise "percent_decode always recovers text encoded by percent_encode"
    percent_decode(result) == Some(text)
  end

  var out = BytesBuilder.new()
  data = text.bytes
  for i in 0..data.size
    b = data.get(i) or stop "URI encoding byte index"
    if (b.to_int.to_char.map(unreserved?) or false)
      out = out.push_byte(b)
    else
      out = out.push_byte(b'%').push_text(Bytes.from_list([b]).to_hex.ascii_uppercase)
    end
  end
  out.build.decode_utf8 or stop "URI encoder emits ASCII"
end

fn percent_decode(text: Text) : Option(Text)
  data = text.bytes
  var out = BytesBuilder.new()
  var i = 0
  while i < data.size
    b = try data.get(i)
    if b == b'%'
      pair = try data.slice(i + 1, i + 3).decode_utf8
      return None if pair.byte_count != 2
      out = out.push_bytes(try Bytes.from_hex(pair))
      i += 3
    else
      out = out.push_byte(b)
      i += 1
    end
  end
  out.build.decode_utf8
end

fn encode_query(pairs: List((Text, Text))) : Text
  promise "decode_query always recovers pairs encoded by encode_query"
    decode_query(result) == Some(pairs)
  end

  pairs.map(fn(pair) "#{percent_encode(pair.0)}=#{percent_encode(pair.1)}" end).join("&")
end

fn decode_query(text: Text) : Option(List((Text, Text)))
  return Some([]) if text.empty?
  var out = []
  for pair in text.split("&")
    (name, value) = pair.split_once("=") or (pair, "")
    out = out.append((try percent_decode(name), try percent_decode(value)))
  end
  Some(out)
end

fn query_params(url: Url) : Option(List((Text, Text)))
  decode_query(url.query or "")
end

fn query_param(url: Url, name: Text) : Option(Text)
  pairs = try query_params(url)
  pairs.find(fn(pair) pair.0 == name end).map(fn(pair) pair.1 end)
end

test "URL parsing retains empty components and handles IPv6 and IPv4"
  v6 = parse("https://[2001:db8::1]:8443/path?#") or stop "IPv6 URI"
  assert v6.host == Some("2001:db8::1")
  assert v6.port == Some(8443)
  assert v6.query == Some("")
  assert v6.fragment == Some("")
  assert v6.to_text == "https://[2001:db8::1]:8443/path?#"
  assert parse("http://[::ffff:127.0.0.1]/").some?
  assert parse("http://127.0.0.1/").some?
  assert parse("http://[1::2::3]/") == None
  assert parse("http://[1.2.3.4::1]/") == None
  assert parse("http://example.org/%qZ") == None
end

test "RFC reference resolution preserves the path, empty query, and fragment rules"
  base = parse("http://a/b/c/d;p?q") or stop "RFC 3986 fixture"
  assert base.resolve("g").map(to_text) == Some("http://a/b/c/g")
  assert base.resolve("../../g").map(to_text) == Some("http://a/g")
  assert base.resolve("//g").map(to_text) == Some("http://g")
  assert base.resolve("?y").map(to_text) == Some("http://a/b/c/d;p?y")
  assert base.resolve("#s").map(to_text) == Some("http://a/b/c/d;p?q#s")
  assert base.resolve("g/../h").map(to_text) == Some("http://a/b/c/h")
  assert base.resolve("g?y/../x").map(to_text) == Some("http://a/b/c/g?y/../x")
  assert base.resolve("g#s/../x").map(to_text) == Some("http://a/b/c/g#s/../x")
  assert base.resolve("../..").map(to_text) == Some("http://a/")
end

test "percent encoding preserves UTF-8 and query order"
  pairs = [("a", "café"), ("a", "x+y &")]
  assert encode_query(pairs) == "a=caf%C3%A9&a=x%2By%20%26"
  assert decode_query(encode_query(pairs)) == Some(pairs)
  assert percent_decode("%C3") == None
  assert percent_decode("%2") == None
end
