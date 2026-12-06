module Csv
expose CsvError(..), parse, parse_with_delimiter, parse_records, encode, encode_with_delimiter
use BytesBuilder

enum CsvError
  InvalidDelimiter
  UnexpectedQuote(line: Int)
  AfterQuote(line: Int)
  UnterminatedQuote(line: Int)
  ExpectedNewline(line: Int)
  DuplicateHeader(Text)
  RecordWidth(row: Int, expected: Int, actual: Int)
end

enum Mode
  FieldStart
  Plain
  Quoted
  QuoteEnd
  NeedLf
end

fn valid_delimiter?(delimiter: Char) : Bool
  delimiter != '\r' and delimiter != '\n' and delimiter != '"'
end

fn parse(text: Text) : Result(List(List(Text)), CsvError)
  parse_with_delimiter(text, ',')
end

fn parse_with_delimiter(text: Text, delimiter: Char) : Result(List(List(Text)), CsvError)
  return Error(InvalidDelimiter) if not valid_delimiter?(delimiter)
  var mode = FieldStart
  var cell = []
  var row = []
  var rows = []
  var line = 1
  for c in text.chars
    if mode == NeedLf
      return Error(ExpectedNewline(line: line)) if c != '\n'
      mode = FieldStart
    else if mode == Quoted
      if c == '"'
        mode = QuoteEnd
      else
        cell = cell.append(c)
      end
    else if c == delimiter
      row = row.append(Text.from_chars(cell))
      cell = []
      mode = FieldStart
    else if c == '\r' or c == '\n'
      rows = rows.append(row.append(Text.from_chars(cell)))
      row = []
      cell = []
      mode = if c == '\r': NeedLf else: FieldStart
    else if c == '"'
      case mode
        FieldStart: mode = Quoted
        QuoteEnd:
          cell = cell.append('"')
          mode = Quoted
        Plain: return Error(UnexpectedQuote(line: line))
        Quoted | NeedLf: stop "CSV parser state"
      end
    else
      return Error(AfterQuote(line: line)) if mode == QuoteEnd
      cell = cell.append(c)
      mode = Plain
    end
    if c == '\n'
      line += 1
    end
  end
  return Error(UnterminatedQuote(line: line)) if mode == Quoted
  return Error(ExpectedNewline(line: line)) if mode == NeedLf
  if mode != FieldStart or not row.empty?
    rows = rows.append(row.append(Text.from_chars(cell)))
  end
  Ok(rows)
end

fn parse_records(text: Text) : Result(List(Map(Text, Text)), CsvError)
  (first, rows) = (try parse(text)).pop_first
  headers = first or []
  var names = Set.empty
  for name in headers
    return Error(DuplicateHeader(name)) if names.contains?(name)
    names = names.add(name)
  end
  var out = []
  var index = 1
  for row in rows
    index += 1
    if row.size != headers.size
      return Error(RecordWidth(row: index, expected: headers.size, actual: row.size))
    end
    out = out.append(headers.zip(row).to_map)
  end
  Ok(out)
end

fn encode(rows: List(List(Text))) : Text
  promise "parse always recovers non-empty CSV rows emitted by encode"
    not rows.all?(fn(row) not row.empty? end) or parse(result) == Ok(rows)
  end

  case encode_with_delimiter(rows, ',')
    Ok(text): text
    Error(_): stop "valid CSV comma delimiter"
  end
end

fn encode_with_delimiter(rows: List(List(Text)), delimiter: Char) : Result(Text, CsvError)
  return Error(InvalidDelimiter) if not valid_delimiter?(delimiter)
  sep = delimiter.to_text
  var out = BytesBuilder.new()
  for row in rows
    line = row.map(fn(cell) encode_cell(cell, sep) end).join(sep)
    out = out.push_text(line).push_text("\r\n")
  end
  Ok(out.build.decode_utf8 or stop "CSV encoder emits UTF-8")
end

fn encode_cell(cell: Text, sep: Text) : Text
  if cell.contains?(sep) or
    cell.contains?('"'.to_text) or
    cell.contains?("\r") or
    cell.contains?("\n")
    "\"#{cell.replace("\"", "\"\"")}\""
  else
    cell
  end
end

test "quoted newlines and doubled quotes round trip with CRLF"
  text = "name,note\r\nMaría,\"first\r\nsecond \"\"line\"\"\"\r\n"
  rows = [["name", "note"], ["María", "first\r\nsecond \"line\""]]
  assert parse(text) == Ok(rows)
  assert encode(rows) == text
  assert parse("a,\n\nb,") == Ok([["a", ""], [""], ["b", ""]])
  assert parse_with_delimiter("a|b\n", '|') == Ok([["a", "b"]])
  assert parse("a,\"b") == Error(UnterminatedQuote(line: 1))
  assert parse("\"a\"x") == Error(AfterQuote(line: 1))
  assert parse("a\rb") == Error(ExpectedNewline(line: 1))
  assert parse_records("name,note\na,b") == Ok([{"name": "a", "note": "b"}])
  assert parse_records("name,name\na,b") == Error(DuplicateHeader("name"))
  assert parse_records("name,note\na") == Error(RecordWidth(row: 2, expected: 2, actual: 1))
end
