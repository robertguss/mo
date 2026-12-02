module Main
durable actor Main
  state Int = 0
  calls paid?
end
fn paid?(_state: Int, _now: Time) : Bool
  true
end
