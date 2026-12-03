module Main
durable actor Main
  state Option(Console) = None
  calls snapshot
end
fn snapshot(_state: Option(Console), _now: Time) : Bool
  true
end
