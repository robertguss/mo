module Main
durable actor Main
  state Int = 0
  calls echo
end
fn echo(_state: Int, _now: Time, value: T) : T
  value
end
