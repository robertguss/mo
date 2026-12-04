module Regex
expose Regex, Match(..), compile, matches?, find, find_all, captures, replace, replace_all, split

struct Regex
  pattern: Text
end

struct Match
  start: Int
  end_at: Int
  text: Text
end

fn compile(pattern: Text) : Result(Regex, Text)
  case Regex.validate_raw(pattern)
    None: Ok(Regex(pattern: pattern))
    Some(reason): Error(reason)
  end
end

fn matches?(regex: Regex, text: Text) : Bool
  not Regex.captures_raw(regex.pattern, text, 1).empty?
end

fn from_range(bytes: Bytes, range: (Int, Int)) : Match
  part = bytes.slice(range.0, range.1).decode_utf8 or stop "regex returns UTF-8 boundaries"
  Match(start: range.0, end_at: range.1, text: part)
end

fn captures(regex: Regex, text: Text) : Option(List(Option(Match)))
  first = try Regex.captures_raw(regex.pattern, text, 1).first
  bytes = text.bytes
  Some(first.map(fn(group) group.map(fn(range) from_range(bytes, range) end) end))
end

fn find(regex: Regex, text: Text) : Option(Match)
  groups = try captures(regex, text)
  groups.first.flatten
end

fn find_all(regex: Regex, text: Text) : List(Match)
  groups = Regex.captures_raw(regex.pattern, text, -1)
  bytes = text.bytes
  groups.filter_map(fn(group) group.first.flatten.map(fn(range) from_range(bytes, range) end) end)
end

fn replace(regex: Regex, text: Text, literal: Text) : Result(Text, Text)
  Regex.replace_raw(regex.pattern, text, literal, 1)
end

fn replace_all(regex: Regex, text: Text, literal: Text) : Result(Text, Text)
  Regex.replace_raw(regex.pattern, text, literal, -1)
end

fn split(regex: Regex, text: Text) : List(Text)
  Regex.split_raw(regex.pattern, text)
end

test "Regex reports UTF-8 byte offsets and optional groups"
  assert compile("(é)([0-9]+)?") is Ok(pattern)
  assert pattern.find("💡é2") == Some(Match(start: 4, end_at: 7, text: "é2"))
  assert pattern.find_all("é2 é").map(fn(found) found.text end) == ["é2", "é"]
  assert pattern.captures("é").map(fn(groups) groups.get(2).flatten end) == Some(None)
  assert pattern.replace_all("é2 é", "$1") == Ok("$1 $1")
  assert pattern.split("xé2yéz") == ["x", "y", "z"]
  assert compile("(").error?
end

test "nested repetition rejects a long nonmatch without backtracking"
  assert compile("^(a+)+$") is Ok(pattern)
  assert not pattern.matches?("#{"a".repeat(100000)}!")
  assert pattern.matches?("aaa")
  assert compile("a".repeat(65537)).error?
end
