module Main
durable actor Main
  state Int = 0
  calls snapshot
  every 0.seconds tick
end
fn snapshot(state: Int, _now: Time) : List(Int)
  [state]
end
fn tick(state: Int, _now: Time) : Int
  state
end
