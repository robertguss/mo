## Arbitrary-precision integer helpers and tests of reference section 14.
module BigInt
expose parse

## Parses a whole BigInt from text (`-` optional, ASCII digits only).
fn parse(text: Text) : Option(BigInt)
  examples
    BigInt.parse("1267650600228229401496703205376") == Some(2.to_big.pow(100))
    BigInt.parse("-42") == Some(-42.to_big)
    BigInt.parse("1_0") == None
  end

  text.to_big
end

test "parse and Text.to_big handle arbitrary precision and invalid syntax"
  assert "0".to_big == Some(0.to_big)
  assert "-0".to_big == Some(0.to_big)
  assert "007".to_big == Some(7.to_big)
  assert BigInt.parse("") == None
  assert BigInt.parse("-") == None
  assert BigInt.parse("+1") == None
  assert BigInt.parse(" 1") == None
  assert BigInt.parse("1.5") == None
  big = 10.to_big.pow(40) + 12345.to_big
  assert BigInt.parse(big.to_text) == Some(big)
  assert BigInt.parse((-big).to_text) == Some(-big)
end
