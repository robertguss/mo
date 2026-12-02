module Main
use Types{Hidden, Visible}
durable actor Main
  state Int = 0
  calls visible, snapshot
end
fn visible(_state: Int, _now: Time, value: Visible) : Option(Visible)
  Some(value)
end
fn snapshot(_state: Int, _now: Time, _value: Hidden) : Bool
  true
end
