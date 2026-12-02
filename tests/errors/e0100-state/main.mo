module Main
durable actor Main
  state Int = 0
  calls snapshot
end
fn snapshot(state: Text, _now: Time) : List(Text)
  [state]
end
