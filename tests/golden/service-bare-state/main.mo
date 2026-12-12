module Main
expose increment
durable actor Main
  state Int = 0
  calls increment
end
fn increment(state: Int, _now: Time) : Int
  state + 1
end

test "a state-shaped reply leaves the actor unchanged"
  actor_handle = Actor.start(Main)
  assert actor_handle.increment == 1
  assert Actor.state(actor_handle) == Ok(0)
end
