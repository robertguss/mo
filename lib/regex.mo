module Regex
expose Regex,
Match(..),
RegexError(..),
compile,
matches?,
find,
find_all,
captures,
replace,
replace_all,
split

struct Regex
  pattern: Text
end

fn compile(pattern: Text) : Result(Regex, RegexError)
  promise "compiled regexes keep matches?, find, find_all, and split consistent"
    case result
      Error(_): true
      Ok(re): re.matches?("") == re.find("").some? and
        re.find_all("aé1").first == re.find("aé1") and
        not re.split("aé1").empty?
    end
  end

  _ = try Regex.validate_pattern(pattern)
  Ok(Regex(pattern: pattern))
end

fn check_match_consistency(pattern: Text, text: Text) : Bool
  promise "compile, matches?, find, find_all, replace_all, and split agree on arbitrary inputs"
    result
  end

  case compile(pattern)
    Error(_): true
    Ok(re):
      first = re.find(text)
      all = re.find_all(text)
      re.matches?(text) == first.some? and
        all.first == first and
        not re.split(text).empty? and
        re.replace_all(text, "").ok.some?
  end
end

fn matches?(regex: Regex, text: Text) : Bool
  not Regex.match_captures(regex.pattern, text, 1).empty?
end

fn captures(regex: Regex, text: Text) : Option(List(Option(Match)))
  Regex.match_captures(regex.pattern, text, 1).first
end

fn find(regex: Regex, text: Text) : Option(Match)
  groups = try captures(regex, text)
  groups.first.flatten
end

fn find_all(regex: Regex, text: Text) : List(Match)
  Regex.match_captures(regex.pattern, text, -1).filter_map(fn(group) group.first.flatten end)
end

fn replace(regex: Regex, text: Text, literal: Text) : Result(Text, RegexError)
  Regex.replace_pattern(regex.pattern, text, literal, 1)
end

fn replace_all(regex: Regex, text: Text, literal: Text) : Result(Text, RegexError)
  Regex.replace_pattern(regex.pattern, text, literal, -1)
end

fn split(regex: Regex, text: Text) : List(Text)
  Regex.split_pattern(regex.pattern, text)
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
