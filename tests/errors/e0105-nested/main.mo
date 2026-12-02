module Main
use Types{Reply}
durable actor Main
  state Int = 0
  calls snapshot
end
fn snapshot(_state: Int, _now: Time) : Option(Reply)
  None
end
