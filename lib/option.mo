module Option
expose or_fail, map, and_then, or_else, filter, some?, none?, flatten, zip, to_result

## Some(v) becomes Ok(v), and None becomes Error(e). The error is computed either way.
fn or_fail(value: Option(T), e: E) : Result(T, E)
  examples
    Some(1).or_fail("none") == Ok(1)
    [1].get(5).or_fail("gone") == Error("gone")
  end

  case value
    Some(v): Ok(v)
    None: Error(e)
  end
end

## Some(f(v)) for Some(v), and None for None; f runs only on a value.
fn map(value: Option(T), f: fn(T) : U) : Option(U)
  examples
    Some(2).map(fn(n) n * 10 end) == Some(20)
    [1].get(5).map(fn(n) n * 10 end) == None
    Some("ab").map(fn(t) t.byte_count end) == Some(2)
  end

  case value
    Some(v): Some(f(v))
    None: None
  end
end

test "Option combinators select and combine present values"
  assert Some(2).and_then(fn(n) Some(n * 3) end) == Some(6)
  assert [1].get(1).or_else(fn() Some(9) end) == Some(9)
  assert Some(3).filter(fn(n) n < 3 end).none?
  assert Some(Some(4)).flatten.some?
  assert Some(1).zip(Some("b")) == Some((1, "b"))
  assert [1].get(1).to_result("missing") == Error("missing")
end

fn and_then(value: Option(T), next: fn(T) : Option(U)) : Option(U)
  case value
    Some(v): next(v)
    None: None
  end
end

fn or_else(value: Option(T), fallback: fn() : Option(T)) : Option(T)
  case value
    Some(_): value
    None: fallback()
  end
end

fn filter(value: Option(T), pred: fn(T) : Bool) : Option(T)
  case value
    Some(v): if pred(v): value else: None
    None: None
  end
end

fn some?(value: Option(T)) : Bool
  value is Some(_)
end

fn none?(value: Option(T)) : Bool
  value is None
end

fn flatten(value: Option(Option(T))) : Option(T)
  value or None
end

fn zip(left: Option(T), right: Option(U)) : Option((T, U))
  case (left, right)
    (Some(a), Some(b)): Some((a, b))
    _: None
  end
end

fn to_result(value: Option(T), error: E) : Result(T, E)
  or_fail(value, error)
end
