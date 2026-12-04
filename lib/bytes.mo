module Bytes
expose contains?, starts_with?, ends_with?

fn contains?(bytes: Bytes, part: Bytes) : Bool
  part.empty? or bytes.find(part, 0).some?
end

fn starts_with?(bytes: Bytes, prefix: Bytes) : Bool
  prefix.size <= bytes.size and bytes.slice(0, prefix.size) == prefix
end

fn ends_with?(bytes: Bytes, suffix: Bytes) : Bool
  suffix.size <= bytes.size and bytes.slice(bytes.size - suffix.size, bytes.size) == suffix
end

test "byte searches work on binary data and empty parts"
  bytes = "éz".bytes
  assert bytes.contains?(bytes.slice(1, 2))
  assert bytes.starts_with?(bytes.slice(0, 1))
  assert bytes.ends_with?("z".bytes)
  assert not bytes.ends_with?("ézz".bytes)
  assert not bytes.contains?("x".bytes)
  assert "".bytes.starts_with?("".bytes)
  assert "".bytes.ends_with?("".bytes)
  assert "".bytes.contains?("".bytes)
end
