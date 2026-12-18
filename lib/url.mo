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
percent_decode_form,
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

enum ComponentKind
  Host
  Userinfo
  Path
  QueryOrFragment
end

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
  return None if not component?(path, Path)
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
  return None if not (query.map(fn(q) component?(q, QueryOrFragment) end) or true)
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
  promise "normalizing an already normalized path is idempotent"
    normalized_path(result) == result
  end

  return "" if path.empty?
  segs = path.split("/")
  n = segs.size
  var pieces: List(Text) = []
  var had_slash = path.starts_with?("/")
  var i = if had_slash: 1 else: 0
  while i < n
    seg = segs.get(i) or ""
    if not had_slash
      if seg != "." and seg != ".."
        pieces = pieces.append(seg)
        had_slash = true
      end
    else
      if seg == "."
        if i == n - 1
          pieces = pieces.append("/")
        end
      else if seg == ".."
        pieces = pieces.pop_last.1
        if i == n - 1
          pieces = pieces.append("/")
        end
      else
        pieces = pieces.append("/#{seg}")
      end
    end
    i += 1
  end
  pieces.join("")
end

fn reference(text: Text) : Option(Reference)
  (left, fragment) = separate(text, "#")
  (hier, query) = separate(left, "?")
  return None if not (query.map(fn(q) component?(q, QueryOrFragment) end) or true)
  return None if not (fragment.map(fn(f) component?(f, QueryOrFragment) end) or true)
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
  return None if not component?(path, Path)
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

fn ascii_letter_byte?(b: Int) : Bool
  (b >= 65 and b <= 90) or (b >= 97 and b <= 122)
end

fn ascii_digit_byte?(b: Int) : Bool
  b >= 48 and b <= 57
end

fn scheme?(name: Text) : Bool
  data = name.bytes
  n = data.size
  return false if n == 0
  first = (data.get(0) or b'\0').to_int
  return false if not ascii_letter_byte?(first)
  var i = 1
  while i < n
    b = (data.get(i) or b'\0').to_int
    if not ascii_letter_byte?(b) and not ascii_digit_byte?(b) and b != 43 and b != 45 and b != 46
      return false
    end
    i += 1
  end
  true
end

fn parse_authority(text: Text) : Option(Authority)
  (user, server) = case text.split_once("@")
    Some((user, host)):
      return None if not component?(user, Userinfo)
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
  return None if not component?(host, Host) or not (port.map(decimal_digits?) or true)
  Some(Authority(userinfo: user, host: host, literal?: false, port: port))
end

fn decimal_digits?(text: Text) : Bool
  data = text.bytes
  var i = 0
  while i < data.size
    b = (data.get(i) or b'\0').to_int
    return false if not ascii_digit_byte?(b)
    i += 1
  end
  true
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

fn hex_bytes?(text: Text) : Bool
  data = text.bytes
  var i = 0
  while i < data.size
    b = (data.get(i) or b'\0').to_int
    return false if not hex_byte?(b)
    i += 1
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
      return false if not hex_bytes?(group)
      count += 1
    end
  end
  if tail.some?: count < 8 else: count == 8
end

fn ipvfuture?(text: Text) : Bool
  case text.ascii_lowercase.drop_prefix("v").and_then(fn(rest) rest.split_once(".") end)
    Some((version, body)):
      return false if version.empty? or body.empty? or not hex_bytes?(version)
      data = body.bytes
      var i = 0
      while i < data.size
        b = (data.get(i) or b'\0').to_int
        return false if not unreserved_byte?(b) and not subdelim_byte?(b) and b != 58
        i += 1
      end
      true
    None: false
  end
end

fn unreserved_byte?(b: Int) : Bool
  ascii_letter_byte?(b) or ascii_digit_byte?(b) or b == 45 or b == 46 or b == 95 or b == 126
end

fn subdelim_byte?(b: Int) : Bool
  b == 33 or b == 36 or b == 38 or (b >= 39 and b <= 44) or b == 59 or b == 61
end

fn hex_byte?(b: Int) : Bool
  (b >= 48 and b <= 57) or (b >= 65 and b <= 70) or (b >= 97 and b <= 102)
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

fn hex_digit_byte(n: Int) : Byte
  if n < 10
    (48 + n).to_byte or b'0'
  else
    (55 + n).to_byte or b'A'
  end
end

fn component_extra_byte?(b: Int, kind: ComponentKind) : Bool
  return true if subdelim_byte?(b)
  case kind
    Host: false
    Userinfo: b == 58
    Path: b == 58 or b == 64 or b == 47
    QueryOrFragment: b == 58 or b == 64 or b == 47 or b == 63
  end
end

fn component?(text: Text, kind: ComponentKind) : Bool
  data = text.bytes
  n = data.size
  var i = 0
  while i < n
    b = (data.get(i) or b'\0').to_int
    if b == 37
      return false if i + 2 >= n
      b1 = (data.get(i + 1) or b'\0').to_int
      b2 = (data.get(i + 2) or b'\0').to_int
      return false if not hex_byte?(b1) or not hex_byte?(b2)
      i += 3
    else
      return false if not unreserved_byte?(b) and not component_extra_byte?(b, kind)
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
  n = data.size
  var i = 0
  while i < n
    b = data.get(i) or stop "URI encoding byte index"
    v = b.to_int
    if unreserved_byte?(v)
      out = out.push_byte(b)
    else
      out = out.push_byte(b'%').push_byte(hex_digit_byte(v / 16)).push_byte(hex_digit_byte(v % 16))
    end
    i += 1
  end
  out.build.decode_utf8 or stop "URI encoder emits ASCII"
end

fn percent_decode(text: Text) : Option(Text)
  data = text.bytes
  n = data.size
  var out = BytesBuilder.new()
  var i = 0
  while i < n
    b = try data.get(i)
    if b == b'%'
      return None if i + 2 >= n
      hi = try hex_nibble((try data.get(i + 1)).to_int)
      lo = try hex_nibble((try data.get(i + 2)).to_int)
      out = out.push_byte((hi * 16 + lo).to_byte or b'\0')
      i += 3
    else
      out = out.push_byte(b)
      i += 1
    end
  end
  out.build.decode_utf8
end

fn percent_decode_form(text: Text) : Option(Text)
  percent_decode(text.replace("+", " "))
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
  assert normalized_path("/a/b/c/./../../g") == "/a/g"
  assert normalized_path("mid/content=5/../6") == "mid/6"
  assert normalized_path("/a/b/.") == "/a/b/"
  assert normalized_path("/a/b/..") == "/a/"
  assert normalized_path("../a") == "a"
end

test "percent encoding preserves UTF-8 and query order"
  pairs = [("a", "café"), ("a", "x+y &")]
  assert encode_query(pairs) == "a=caf%C3%A9&a=x%2By%20%26"
  assert decode_query(encode_query(pairs)) == Some(pairs)
  assert percent_decode("%C3") == None
  assert percent_decode("%2") == None
  assert percent_decode_form("hello+world%2B1") == Some("hello world+1")
end
