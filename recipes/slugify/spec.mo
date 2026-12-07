module Spec
use Slugify

fn witness_signatures(input: Text, opts: Slugify.Options) : (Slugify.Options, Text, Text)
  (Slugify.default_options(), Slugify.slugify(input), Slugify.slugify_with(input, opts))
end

fn valid_slug_char?(c: Char, sep: Char) : Bool
  (c >= 'a' and c <= 'z') or (c >= '0' and c <= '9') or c == sep
end

fn valid_slug?(text: Text, sep: Char) : Bool
  return true if text.empty?
  sep_text = sep.to_text
  return false if text.starts_with?(sep_text) or text.ends_with?(sep_text)
  return false if text.contains?("#{sep_text}#{sep_text}")
  text.chars.all?(fn(c) valid_slug_char?(c, sep) end)
end

fn has_ascii_alnum?(text: Text) : Bool
  text.ascii_lowercase.chars.any?(fn(c) (c >= 'a' and c <= 'z') or (c >= '0' and c <= '9') end)
end

fn check_slugify(input: Text) : Text
  promise "slugify produces canonical lowercase ASCII slugs, is idempotent, and preserves ASCII alphanumerics"
    valid_slug?(result, '-') and
      Slugify.slugify(result) == result and (not has_ascii_alnum?(input) or not result.empty?)
  end

  Slugify.slugify(input)
end

fn check_max_length(input: Text, limit: Int) : Text
  promise "slugify_with respects max_length when positive, stays valid for all limits, and never ends with separator"
    valid_slug?(result, '-') and (limit <= 0 or result.byte_count <= limit)
  end

  Slugify.slugify_with(input, Slugify.Options(separator: '-', max_length: limit))
end

test "slugify normalizes punctuation, spaces, and case"
  assert Slugify.slugify("Hello, World!") == "hello-world"
  assert Slugify.slugify("  Multiple   Spaces---and___Symbols!!  ") == "multiple-spaces-and-symbols"
  assert Slugify.slugify("Mo 0.9.5 Release") == "mo-0-9-5-release"
  assert Slugify.slugify("!!!") == ""
  assert Slugify.slugify("") == ""
end

test "slugify_with supports custom separators and bounded length"
  opts = Slugify.Options(separator: '_', max_length: 12)
  out = Slugify.slugify_with("Hello World From Mo", opts)
  assert out == "hello_world"
  assert out.byte_count <= 12
  assert not out.ends_with?("_")
  assert valid_slug?(out, '_')
  assert Slugify.slugify_with("Hello World", Slugify.Options(separator: '_', max_length: 0)) ==
    "hello_world"
  assert Slugify.slugify_with("Hello World", Slugify.default_options()) == "hello-world"
end
