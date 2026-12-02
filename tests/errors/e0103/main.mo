module Main
durable actor Main
  state Int = "wrong"
  calls snapshot
end
fn snapshot(state: Int, _now: Time) : List(Int)
  [state]
end
