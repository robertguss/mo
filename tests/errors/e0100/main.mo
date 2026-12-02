module Main
durable actor Main
  state Int = 0
  calls snapshot
end
fn snapshot(state: Int) : List(Int)
  [state]
end
