## Floating-point constants, helpers, and tests of reference section 14.
module Float
expose pi, infinity, nan, finite?, parse

## Closest Float to pi.
pi = 3.141592653589793e0

## Positive IEEE-754 infinity.
infinity = 1e0 / 0e0

## Quiet IEEE-754 not-a-number value.
nan = 0e0 / 0e0

## True when x is finite (neither NaN nor infinite).
fn finite?(x: Float) : Bool
  examples
    1.5e0.finite? == true
    Float.infinity.finite? == false
    Float.nan.finite? == false
  end

  not x.nan? and not x.infinite?
end

## Parses a Float from text using `Text.to_float`.
fn parse(text: Text) : Option(Float)
  examples
    Float.parse("1e-6") == Some(1e-6)
    Float.parse("inf") == Some(Float.infinity)
    Float.parse("bad") == None
  end

  text.to_float
end

test "constants and finite? classify normal, infinite, and NaN values"
  assert Float.pi > 3.14159e0
  assert Float.pi < 3.14160e0
  assert Float.infinity.infinite?
  assert (-Float.infinity).infinite?
  assert Float.nan.nan?
  assert not Float.nan.finite?
  assert not Float.infinity.finite?
  assert not (-Float.infinity).finite?
  assert 0e0.finite?
  assert 1e-6.finite?
end

test "Float.min and Float.max obey IEEE-754 signed zero and NaN propagation"
  neg_zero = -0e0
  pos_zero = 0e0
  assert Float.min(neg_zero, pos_zero).to_text == "-0"
  assert Float.min(pos_zero, neg_zero).to_text == "-0"
  assert Float.max(neg_zero, pos_zero).to_text == "0"
  assert Float.max(pos_zero, neg_zero).to_text == "0"
  assert Float.min(1e0, Float.nan).nan?
  assert Float.min(Float.nan, 1e0).nan?
  assert Float.max(1e0, Float.nan).nan?
  assert Float.max(Float.nan, 1e0).nan?
  assert Float.min(-Float.infinity, Float.infinity) == -Float.infinity
  assert Float.max(-Float.infinity, Float.infinity) == Float.infinity
end

test "Float.to_int converts finite whole numbers within signed 64-bit Int"
  assert 0e0.to_int == Some(0)
  assert (-0e0).to_int == Some(0)
  assert 42e0.to_int == Some(42)
  assert (-42e0).to_int == Some(-42)
  assert 1.5e0.to_int == None
  assert Float.nan.to_int == None
  assert Float.infinity.to_int == None
  assert (-Float.infinity).to_int == None
  assert (-9223372036854775808e0).to_int == Some(-9223372036854775808)
  assert 9223372036854775808e0.to_int == None
  assert 9223372036854774784e0.to_int == Some(9223372036854774784)
end
