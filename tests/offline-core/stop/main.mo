module Main
struct Tally
  total: Int
  parts: Int
end
durable actor Main
  state Tally = Tally(total: 10, parts: 3)
  calls halt
end
fn halt(state: Tally, _now: Time, n: Int) : Bool
  if n > state.total - state.parts
    stop "more than the room left"
  end
  true
end
