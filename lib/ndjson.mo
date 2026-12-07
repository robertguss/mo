module Ndjson
expose NdjsonError(..), parse, encode, decode_as, encode_from
use Json

enum NdjsonError
  Syntax(line: Int, error: Json.JsonError)
  Decode(line: Int, error: Json.JsonDecodeError)
end

fn round_trip_stream(nums: List(Int), labels: List(Text)) : List(Json)
  promise "any NDJSON value stream encodes and parses back identically"
    parse(encode(result)) == Ok(result)
  end

  var values: List(Json) = []
  for n in nums
    values = values.append(Json.int(n))
  end
  for s in labels
    values = values.append(Json.String(s))
  end
  values
end

fn parse(text: Text) : Result(List(Json), NdjsonError)
  var out = []
  var line = 0
  for row in text.lines
    line += 1
    continue if row.trim.empty?
    case Json.parse(row)
      Ok(value): out = out.append(value)
      Error(error): return Error(Syntax(line: line, error: error))
    end
  end
  Ok(out)
end

fn encode(values: List(Json)) : Text
  encode_from(values)
end

fn decode_as[T](text: Text) : Result(List(T), NdjsonError) where T: Json
  var out = []
  var line = 0
  for row in text.lines
    line += 1
    continue if row.trim.empty?
    case Json.decode[T](row)
      Ok(value): out = out.append(value)
      Error(error): return Error(Decode(line: line, error: error))
    end
  end
  Ok(out)
end

fn encode_from[T](values: List(T)) : Text where T: Json
  return "" if values.empty?
  "#{values.map(fn(value) Json.encode(value) end).join("\n")}\n"
end

struct Record
  id: Int
end

fn encode_text_lines(items: List(Text)) : Text
  promise "decode_as recovers every Text list encoded by encode_from"
    decode_as[Text](result) == Ok(items)
  end

  encode_from(items)
end

test "each JSON error retains its 1-based input line"
  assert parse("1\r\n\r\nfalse") == Ok([Json.int(1), Json.Boolean(false)])
  assert parse("1\n\n[") is Error(Syntax(line: 3, error: _))
  assert decode_as[Record]("{\"id\":1}\n{}") is Error(Decode(line: 2, error: _))
  values = [Record(id: 4), Record(id: 5)]
  assert encode_from(values) == "{\"id\":4}\n{\"id\":5}\n"
  assert decode_as[Record](encode_from(values)) == Ok(values)
end
