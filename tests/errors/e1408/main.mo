module Main
durable actor Main
  state Int = stop "initializer must not run"
  calls snapshot
end
fn snapshot(state: Int, _now: Time) : List(Int)
  [state]
end
