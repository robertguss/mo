module Main
durable actor Main
  state Int = 0
  calls snapshot
end
fn snapshot(_state: Int, _now: Time) : Option(fn() : Int)
  None
end
