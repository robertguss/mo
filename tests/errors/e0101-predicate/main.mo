module Main
durable actor Main
  state Bool = false
  calls active?
end
fn active?(state: Bool, _now: Time) : Bool
  not state
end
