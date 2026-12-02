module Main
durable actor Main
  state Int = 0
  calls snapshot, snapshot
end
fn snapshot(state: Int, _now: Time) : List(Int)
  [state]
end
