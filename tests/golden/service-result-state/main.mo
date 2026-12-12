module Main
durable actor Main
  state Int = 0
  calls change
end
fn change(state: Int, _now: Time) : Result(Int, Text)
  Ok(state + 1)
end

test "a state-shaped reply leaves the actor unchanged"
  actor_handle = Actor.start(Main)
  assert actor_handle.change == Ok(1)
  assert Actor.state(actor_handle) == Ok(0)
end
