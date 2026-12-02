module Main
durable actor Main
  state Int = 0
  calls change
end
fn change(state: Int, _now: Time) : Result(Int, Text)
  Ok(state + 1)
end
