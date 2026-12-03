module Main
durable actor Main
  state Int = 0
  calls increment
end
## Add one.
fn increment(state: Int, _now: Time) : Int
  state + 1
end
fn apply(state: Int, now: Time) : Int
  alias = increment
  alias(state, now)
end
