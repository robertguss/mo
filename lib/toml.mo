module Toml
expose Toml(..), TomlError(..), parse, to_json, decode
use Date
use Json

enum Toml
  String(Text)
  Integer(Int)
  Floating(Float)
  Boolean(Bool)
  OffsetDateTime(Text)
  LocalDateTime(Text)
  LocalDate(Text)
  LocalTime(Text)
  Array(List(Toml))
  Table(Map(Text, Toml))
end

enum TomlError
  Invalid(line: Int, column: Int, message: Text)
  Decode(Json.JsonDecodeError)
end

enum Form
  Implicit
  Dotted
  Explicit
end

enum TomlEntry
  Scalar(Toml)
  Fields(form: Form, values: Map(Text, TomlEntry))
  TableArray(List(TomlEntry))
end

enum Change
  Assign(Toml)
  Declare
  AppendTable
end

struct Cursor
  text: List(Char)
  at: Int
end

fn round_trip_toml_document(n: Int, flag: Bool, text: Text) : Result(Toml, TomlError)
  promise "any constructed TOML document parses and converts to JSON that round-trips through Json.parse"
    case result
      Error(_): false
      Ok(value):
        json = to_json(value)
        Json.parse(json.to_text) == Ok(json)
    end
  end

  b = if flag: "true" else: "false"
  doc = "n = #{n}\nflag = #{b}\n[meta]\nlabel = #{Json.String(text).to_text}\n"
  parse(doc)
end

fn parse(text: Text) : Result(Toml, TomlError)
  chars = text.replace("\r\n", "\n").chars
  var cursor = Cursor(text: chars, at: 0)
  for char in chars
    if char != '\n' and char != '\t' and (char.code < 32 or char.code == 127)
      return Error(issue(cursor, "unexpected control character"))
    end
    cursor = advance(cursor, 1)
  end
  cursor = Cursor(text: chars, at: 0)
  var root = Fields(form: Explicit, values: {})
  var context = []
  cursor = trivia(cursor, true)
  while peek(cursor).some?
    beginning = cursor
    if peek(cursor) == Some('[')
      cursor = advance(cursor, 1)
      array? = peek(cursor) == Some('[')
      if array?
        cursor = advance(cursor, 1)
      end
      (name, after) = try key(cursor)
      cursor = try expect(after, ']')
      if array?
        cursor = try expect(cursor, ']')
      end
      change = if array?: AppendTable else: Declare
      root = try apply(root, name, 0, change, name.size).to_result(
        issue(beginning, "duplicate or conflicting table")
      )
      context = name
    else
      (parts, after_key) = try key(cursor)
      after = try expect(after_key, '=')
      (value, rest) = try read_value(after, 0)
      address = context.concat(parts)
      return Error(issue(beginning, "key nesting exceeds 128 levels")) if address.size > 128
      root = try apply(root, address, 0, Assign(value), context.size).to_result(
        issue(beginning, "duplicate or conflicting key")
      )
      cursor = rest
    end
    cursor = trivia(cursor, false)
    if peek(cursor).some? and peek(cursor) != Some('\n')
      return Error(issue(cursor, "expected the end of the line"))
    end
    cursor = trivia(cursor, true)
  end
  Ok(materialize(root))
end

fn apply(entry: TomlEntry, path: List(Text), index: Int, change: Change, dotted_from: Int) : Option(
  TomlEntry
)
  name = try path.get(index)
  case entry
    Scalar(_): None
    TableArray(items):
      (last, prefix) = items.pop_last
      updated = try apply(try last, path, index, change, dotted_from)
      Some(TableArray(prefix.append(updated)))
    Fields(form: form, values: fields):
      previous = fields.get(name)
      if index + 1 == path.size
        val = try change_leaf(previous, change)
        return Some(Fields(form: form, values: fields.set(name, val)))
      end
      mode = if change is Assign(_) and index >= dotted_from: Dotted else: Implicit
      child = previous or Fields(form: mode, values: {})
      if mode == Dotted and child is Fields(form: Explicit, values: _)
        return None
      end
      value = try apply(child, path, index + 1, change, dotted_from)
      Some(Fields(form: form, values: fields.set(name, value)))
  end
end

fn change_leaf(previous: Option(TomlEntry), change: Change) : Option(TomlEntry)
  case change
    Assign(value): if previous.none?: Some(Scalar(value)) else: None
    Declare:
      case previous
        None: Some(Fields(form: Explicit, values: {}))
        Some(Fields(form: Implicit, values: fields)): Some(Fields(form: Explicit, values: fields))
        else: None
      end
    AppendTable:
      item = Fields(form: Explicit, values: {})
      case previous
        None: Some(TableArray([item]))
        Some(TableArray(items)): Some(TableArray(items.append(item)))
        else: None
      end
  end
end

fn materialize(entry: TomlEntry) : Toml
  case entry
    Scalar(value): value
    Fields(form: _, values: fields): Table(fields.map_values(materialize))
    TableArray(items): Array(items.map(materialize))
  end
end

fn peek(cursor: Cursor) : Option(Char)
  cursor.text.get(cursor.at)
end

fn next(cursor: Cursor, offset: Int) : Option(Char)
  cursor.text.get(cursor.at + offset)
end

fn advance(cursor: Cursor, count: Int) : Cursor
  var changed = cursor
  changed.at += count
  changed
end

fn issue(cursor: Cursor, message: Text) : TomlError
  var line = 1
  var column = 1
  for char in cursor.text.take(cursor.at)
    if char == '\n'
      line += 1
      column = 1
    else
      column += 1
    end
  end
  Invalid(line: line, column: column, message: message)
end

fn horizontal?(char: Char) : Bool
  char == ' ' or char == '\t'
end

fn space(cursor: Cursor) : Cursor
  var out = cursor
  while peek(out).map(horizontal?) or false
    out = advance(out, 1)
  end
  out
end

fn trivia(cursor: Cursor, lines?: Bool) : Cursor
  var out = space(cursor)
  while peek(out) == Some('#') or (lines? and peek(out) == Some('\n'))
    if peek(out) == Some('#')
      while peek(out).some? and peek(out) != Some('\n')
        out = advance(out, 1)
      end
      break if not lines?
    else
      out = space(advance(out, 1))
    end
  end
  out
end

fn expect(cursor: Cursor, char: Char) : Result(Cursor, TomlError)
  if peek(cursor) == Some(char)
    Ok(advance(cursor, 1))
  else
    Error(issue(cursor, "expected #{char}"))
  end
end

fn key(start: Cursor) : Result((List(Text), Cursor), TomlError)
  var cursor = space(start)
  var names = []
  while true
    (name, after) = try key_part(cursor)
    names = names.append(name)
    return Error(issue(cursor, "key nesting exceeds 128 levels")) if names.size > 128
    cursor = space(after)
    break if peek(cursor) != Some('.')
    cursor = space(advance(cursor, 1))
  end
  Ok((names, cursor))
end

fn key_part(cursor: Cursor) : Result((Text, Cursor), TomlError)
  opening = try peek(cursor).to_result(issue(cursor, "expected a key"))
  if opening == '"' or opening == '\''
    return read_string(cursor, opening, false)
  end
  var after = cursor
  var chars = []
  while peek(after) is Some(char) and bare_key?(char)
    chars = chars.append(char)
    after = advance(after, 1)
  end
  return Error(issue(cursor, "expected a key")) if chars.empty?
  Ok((Text.from_chars(chars), after))
end

fn bare_key?(char: Char) : Bool
  char.ascii_letter? or char.ascii_digit? or char == '-' or char == '_'
end

fn read_value(cursor: Cursor, depth: Int) : Result((Toml, Cursor), TomlError)
  at = space(cursor)
  return Error(issue(at, "value nesting exceeds 128 levels")) if depth > 128
  case peek(at)
    Some('"'): try_string(at, '"')
    Some('\''): try_string(at, '\'')
    Some('['): read_array(advance(at, 1), depth + 1)
    Some('{'): read_inline(advance(at, 1), depth + 1)
    else: read_scalar(at)
  end
end

fn try_string(cursor: Cursor, quote: Char) : Result((Toml, Cursor), TomlError)
  (text, after) = try read_string(cursor, quote, true)
  Ok((String(text), after))
end

fn read_string(cursor: Cursor, quote: Char, allow_multiline?: Bool) : Result(
  (Text, Cursor),
  TomlError
)
  var at = advance(cursor, 1)
  multiline? = allow_multiline? and peek(at) == Some(quote) and next(at, 1) == Some(quote)
  if multiline?
    at = advance(at, 2)
    if peek(at) == Some('\n')
      at = advance(at, 1)
    end
  end
  var chars = []
  while peek(at) is Some(char)
    if char == quote
      if not multiline?
        return Ok((Text.from_chars(chars), advance(at, 1)))
      end
      if next(at, 1) == Some(quote) and next(at, 2) == Some(quote)
        at = advance(at, 3)
        for _ in 0..2
          break if peek(at) != Some(quote)
          chars = chars.append(quote)
          at = advance(at, 1)
        end
        return Ok((Text.from_chars(chars), at))
      end
    else if char == '\\' and quote == '"'
      at = advance(at, 1)
      continuation = space(at)
      if multiline? and peek(continuation) == Some('\n')
        at = advance(continuation, 1)
        while peek(at) is Some(white) and (horizontal?(white) or white == '\n')
          at = advance(at, 1)
        end
      else
        (next_char, after) = try escape(at)
        chars = chars.append(next_char)
        at = after
      end
      continue
    end
    if char != '\t' and (char.code < 32 or char.code == 127)
      return Error(issue(at, "unexpected control character in string")) if not multiline? or
        char != '\n'
    end
    chars = chars.append(char)
    at = advance(at, 1)
  end
  Error(issue(cursor, "unterminated string"))
end

fn escape(cursor: Cursor) : Result((Char, Cursor), TomlError)
  code = try peek(cursor).to_result(issue(cursor, "unterminated escape"))
  after = advance(cursor, 1)
  case code
    'b': Ok(('\u{8}', after))
    't': Ok(('\t', after))
    'n': Ok(('\n', after))
    'f': Ok(('\u{C}', after))
    'r': Ok(('\r', after))
    '"': Ok(('"', after))
    '\\': Ok(('\\', after))
    'u': unicode(after, 4)
    'U': unicode(after, 8)
    _: Error(issue(cursor, "unknown escape"))
  end
end

fn unicode(cursor: Cursor, width: Int) : Result((Char, Cursor), TomlError)
  var code = 0
  for i in 0..width
    char = try next(cursor, i).to_result(issue(cursor, "incomplete Unicode escape"))
    digit = try digit_value(char, 16).to_result(issue(cursor, "invalid Unicode escape"))
    code = 16 * code + digit
  end
  value = try code.to_char.to_result(issue(cursor, "invalid Unicode scalar value"))
  Ok((value, advance(cursor, width)))
end

fn read_array(start: Cursor, depth: Int) : Result((Toml, Cursor), TomlError)
  var cursor = trivia(start, true)
  var values = []
  while peek(cursor) != Some(']')
    (value, after) = try read_value(cursor, depth)
    values = values.append(value)
    cursor = trivia(after, true)
    break if peek(cursor) == Some(']')
    cursor = trivia(try expect(cursor, ','), true)
  end
  Ok((Array(values), advance(cursor, 1)))
end

fn read_inline(start: Cursor, depth: Int) : Result((Toml, Cursor), TomlError)
  var cursor = space(start)
  var table = Fields(form: Explicit, values: {})
  if peek(cursor) == Some('}')
    return Ok((materialize(table), advance(cursor, 1)))
  end
  while true
    beginning = cursor
    (name, after_key) = try key(cursor)
    next_depth = depth + name.size - 1
    return Error(issue(beginning, "value nesting exceeds 128 levels")) if next_depth > 128
    (value, after) = try read_value(try expect(after_key, '='), next_depth)
    table = try apply(table, name, 0, Assign(value), 0).to_result(
      issue(beginning, "duplicate inline key")
    )
    cursor = space(after)
    if peek(cursor) == Some('}')
      return Ok((materialize(table), advance(cursor, 1)))
    end
    cursor = space(try expect(cursor, ','))
  end
  Error(issue(cursor, "unterminated inline table"))
end

fn read_scalar(cursor: Cursor) : Result((Toml, Cursor), TomlError)
  (initial, rest) = token(cursor)
  var raw = initial
  var after = rest
  if date?(initial) and peek(after) == Some(' ')
    (suffix, end_at) = token(advance(after, 1))
    if suffix.byte_count >= 8 and suffix.slice(2, 3) == ":"
      raw = "#{initial}T#{suffix}"
      after = end_at
    end
  end
  value = try scalar(raw).to_result(issue(cursor, "invalid bare value"))
  Ok((value, after))
end

fn token(cursor: Cursor) : (Text, Cursor)
  var after = cursor
  var chars = []
  while peek(after) is Some(char) and
    not horizontal?(char) and
    not ['\n', '#', ',', ']', '}'].contains?(char)
    chars = chars.append(char)
    after = advance(after, 1)
  end
  (Text.from_chars(chars), after)
end

fn scalar(raw: Text) : Option(Toml)
  if raw == "true" or raw == "false"
    return Some(Boolean(raw == "true"))
  end
  if raw == "inf" or raw == "+inf" or raw == "-inf"
    return Some(Floating(if raw == "-inf": -Float.infinity else: Float.infinity))
  end
  if raw == "nan" or raw == "+nan" or raw == "-nan"
    return Some(Floating(if raw == "-nan": -Float.nan else: Float.nan))
  end
  if raw.slice(4, 5) == "-" and raw.slice(7, 8) == "-"
    return date_value(raw)
  end
  if raw.slice(2, 3) == ":"
    return if time?(raw): Some(LocalTime(raw)) else: None
  end
  if raw.starts_with?("0x")
    return radix_integer(raw, 16).map(fn(n) Integer(n) end)
  end
  if raw.starts_with?("0o")
    return radix_integer(raw, 8).map(fn(n) Integer(n) end)
  end
  if raw.starts_with?("0b")
    return radix_integer(raw, 2).map(fn(n) Integer(n) end)
  end
  number(raw)
end

fn date_value(raw: Text) : Option(Toml)
  return None if not date?(raw.slice(0, 10))
  return Some(LocalDate(raw)) if raw.byte_count == 10
  separator = raw.slice(10, 11)
  return None if separator != "T" and separator != "t"
  clock = raw.slice(11, raw.char_count)
  if time?(clock)
    return Some(LocalDateTime(raw))
  end
  normalized = raw.ascii_uppercase
  if Time.parse(normalized).some?: Some(OffsetDateTime(raw)) else: None
end

fn date?(raw: Text) : Bool
  positions = raw.split("-")
  if positions.map(fn(part) part.byte_count end) != [4, 2, 2]
    return false
  end
  if not positions.all?(ascii_digits?)
    return false
  end
  year = (positions.get(0) or "").to_int or 0
  month = (positions.get(1) or "").to_int or 0
  day = (positions.get(2) or "").to_int or 0
  Date.from_ymd(year, month, day).some?
end

fn time?(raw: Text) : Bool
  (whole, frac) = case raw.split_once(".")
    Some((head, tail)): (head, Some(tail))
    None: (raw, None)
  end
  if not (frac.map(ascii_digits?) or true)
    return false
  end
  pieces = whole.split(":")
  if pieces.map(fn(part) part.byte_count end) != [2, 2, 2] or not pieces.all?(ascii_digits?)
    return false
  end
  hour = (pieces.get(0) or "").to_int or 99
  minute = (pieces.get(1) or "").to_int or 99
  second = (pieces.get(2) or "").to_int or 99
  hour < 24 and minute < 60 and second < 60
end

fn ascii_digits?(raw: Text) : Bool
  not raw.empty? and raw.chars.all?(fn(char) char.ascii_digit? end)
end

fn digit_value(char: Char, base: Int) : Option(Int)
  value = if char.ascii_digit?: char.code - '0'.code else: char.ascii_lowercase.code - 'a'.code + 10
  return None if not char.ascii_digit? and (
    char.ascii_lowercase < 'a' or char.ascii_lowercase > 'f'
  )
  if value < base: Some(value) else: None
end

fn digits(raw: Text, base: Int) : Option(Text)
  parts = raw.split("_")
  if parts.all?(fn(p) not p.empty? and p.chars.all?(fn(c) digit_value(c, base).some? end) end)
    Some(parts.join(""))
  else
    None
  end
end

fn radix_integer(raw: Text, base: Int) : Option(Int)
  numeral = try digits(raw.slice(2, raw.char_count), base)
  var value = 0
  for char in numeral.chars
    prefix = try value.checked_mul(base)
    value = try prefix.checked_add(try digit_value(char, base))
  end
  Some(value)
end

fn signed(raw: Text) : (Text, Text)
  if raw.starts_with?("+") or raw.starts_with?("-")
    (raw.slice(0, 1), raw.slice(1, raw.char_count))
  else
    ("", raw)
  end
end

fn number(raw: Text) : Option(Toml)
  (prefix, unsigned) = signed(raw)
  sign = if prefix == "-": "-" else: ""
  (mantissa, exponent) = case unsigned.ascii_lowercase.split_once("e")
    Some((mantissa, exp)):
      (power_sign, power_digits) = signed(exp)
      power = try digits(power_digits, 10)
      (mantissa, Some("e#{power_sign}#{power}"))
    None: (unsigned, None)
  end
  (whole, fractional) = case mantissa.split_once(".")
    Some((whole, fraction)): (whole, Some(try digits(fraction, 10)))
    None: (mantissa, None)
  end
  whole_digits = try digits(whole, 10)
  return None if whole_digits.byte_count > 1 and whole_digits.starts_with?("0")
  if fractional.some? or exponent.some?
    fraction = fractional.map(fn(f) ".#{f}" end) or ""
    exp = exponent or ""
    Float.parse("#{sign}#{whole_digits}#{fraction}#{exp}").map(fn(n) Floating(n) end)
  else
    "#{sign}#{whole_digits}".to_int.map(fn(n) Integer(n) end)
  end
end

fn to_json(value: Toml) : Json
  case value
    String(s) | OffsetDateTime(s) | LocalDateTime(s) | LocalDate(s) | LocalTime(s): Json.String(s)
    Integer(n): Json.int(n)
    Floating(n): Json.float(n) or Json.String(n.to_text)
    Boolean(flag): Json.Boolean(flag)
    Array(items): Json.Array(items.map(to_json))
    Table(fields): Json.Object(fields.map_values(to_json))
  end
end

fn decode[T](text: Text) : Result(T, TomlError) where T: Json
  parsed = try parse(text)
  case Json.from_json[T](to_json(parsed))
    Ok(value): Ok(value)
    Error(error): Error(Decode(error))
  end
end

struct Config
  name: Text
  enabled: Bool
  count: Int
end

fn encode_config_round_trip(name: Text, enabled: Bool, count: Int) : Result(Config, TomlError)
  promise "formatted TOML config decodes back to the original fields"
    name.contains?("\u{7f}") or result == Ok(Config(name: name, enabled: enabled, count: count))
  end

  encoded_name = Json.encode(name)
  flag = if enabled: "true" else: "false"
  doc = "name = #{encoded_name}\nenabled = #{flag}\ncount = #{count}\n"
  decode[Config](doc)
end

test "typed config reuses JSON field decoding"
  actual = decode[Config]("name = \"café\"\r\nenabled = true\r\ncount = 0x2a\r\n")
  assert actual == Ok(Config(name: "café", enabled: true, count: 42))
  assert decode[Config]("name = 'a'") is Error(Decode(_))
end

test "TOML tables, arrays of tables, dotted keys and inline values"
  raw = "a.b = 0o17\nfruit.apple = { color = 'red', seeds = [1, 2,] }\n"
  assert parse(raw).ok.map(to_json).map(fn(j) j.to_text end) ==
    Some("{\"a\":{\"b\":15},\"fruit\":{\"apple\":{\"color\":\"red\",\"seeds\":[1,2]}}}")
  building = "[[items]]\nname='a'\n[[items]]\nname='b'\n[items.details]\nready=true\n"
  assert parse(building).ok.map(to_json).map(fn(j) j.to_text end) ==
    Some("{\"items\":[{\"name\":\"a\"},{\"name\":\"b\",\"details\":{\"ready\":true}}]}")
  assert parse("a.b=1\n[a]\n") is Error(Invalid(line: 2, column: 1, message: _))
  assert parse("a=1\na=2") is Error(Invalid(line: 2, column: 1, message: _))
  assert parse("a={}\na.b=1") is Error(Invalid(line: 2, column: 1, message: _))
end

test "TOML accepts Unicode escapes and date variants with strict numeric syntax"
  assert parse("x=\"\\u00E9\"\n") == Ok(Table({"x": String("é")}))
  assert parse("x = 1979-05-27 07:32:00Z") ==
    Ok(Table({"x": OffsetDateTime("1979-05-27T07:32:00Z")}))
  assert parse("x = 1979-05-27") == Ok(Table({"x": LocalDate("1979-05-27")}))
  assert parse("x = 07:32:00.123") == Ok(Table({"x": LocalTime("07:32:00.123")}))
  assert parse("x=+1_000.25e-1") == Ok(Table({"x": Floating(100.025)}))
  assert parse("x=00.5").error?
  assert parse("x=0x_1").error?
  assert parse("x=-0x1").error?
  assert parse("x=1__0").error?
  assert parse("x=2025-02-29").error?
  var nested = "1"
  for _ in 0..10
    nested = "{ a.b.c.d.e.f.g.h.i.j.k.l.m.n = #{nested} }"
  end
  assert parse("root = #{nested}") is Error(Invalid(line: _, column: _, message: _))
end
