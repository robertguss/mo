module Main
expose increment
durable actor Main
  state Int = 0
  calls increment
end
fn increment(state: Int, _now: Time) : Int
  state + 1
end
