module Main

fn require_id(x: Int, bad: Bool, msg: Text) : Int
  if bad
    stop msg
  else
    stop "id=#{x}"
  end
end

fn main_or(opt: Option(Int), res: Result(Int, Text), tag: Text) : Int
  a = opt or stop "missing #{tag}"
  b = res or stop "error #{tag}"
  a + b
end

test "option and result or stop succeed when present"
  assert main_or(Some(3), Ok(4), "ok") == 7
end

test "interpolated stop formats dynamic detail"
  assert require_id(42, false, "unused") == 0
end

test "option or stop reports computed detail"
  assert main_or(None, Ok(1), "opt") == 0
end

test "result or stop reports computed detail"
  assert main_or(Some(1), Error("boom"), "res") == 0
end

test "conditional stop uses dynamic text"
  assert require_id(7, true, "guarded stop") == 0
end
