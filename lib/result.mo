module Result
expose map, map_error, and_then, or_else, unwrap_or, ok?, error?, ok, error

## Ok(f(v)) for Ok(v); an Error stays as it is, and f doesn't run.
fn map(result: Result(T, E), f: fn(T) : U) : Result(U, E)
  examples
    Some(2).or_fail("none").map(fn(n) n * 10 end) == Ok(20)
    [1].get(5).or_fail("gone").map(fn(n) n * 10 end) == Error("gone")
  end

  case result
    Ok(v): Ok(f(v))
    Error(e): Error(e)
  end
end

## Error(f(e)) for Error(e); an Ok stays as it is, and f doesn't run.
fn map_error(result: Result(T, E), f: fn(E) : F) : Result(T, F)
  examples
    [1].get(5).or_fail("gone").map_error(fn(t) t.byte_count end) == Error(4)
    Some(2).or_fail("none").map_error(fn(t) t.byte_count end) == Ok(2)
  end

  case result
    Ok(v): Ok(v)
    Error(e): Error(f(e))
  end
end

test "Result combinators transform only the matching case"
  assert Some(2).or_fail("").and_then(fn(n) Some(n * 3).or_fail("") end).ok == Some(6)
  assert [1].get(1).or_fail("absent").or_else(fn(e) Some(e.byte_count).or_fail(false) end).ok?
  assert [1].get(1).or_fail("absent").unwrap_or(7) == 7
  assert [1].get(1).or_fail("absent").error == Some("absent")
  assert [1].get(1).or_fail("absent").error?
end

fn and_then(result: Result(T, E), next: fn(T) : Result(U, E)) : Result(U, E)
  case result
    Ok(v): next(v)
    Error(e): Error(e)
  end
end

fn or_else(result: Result(T, E), fallback: fn(E) : Result(T, F)) : Result(T, F)
  case result
    Ok(v): Ok(v)
    Error(e): fallback(e)
  end
end

fn unwrap_or(result: Result(T, E), fallback: T) : T
  case result
    Ok(v): v
    Error(_): fallback
  end
end

fn ok?(result: Result(T, E)) : Bool
  result is Ok(_)
end

fn error?(result: Result(T, E)) : Bool
  result is Error(_)
end

fn ok(result: Result(T, E)) : Option(T)
  case result
    Ok(v): Some(v)
    Error(_): None
  end
end

fn error(result: Result(T, E)) : Option(E)
  case result
    Ok(_): None
    Error(e): Some(e)
  end
end
