module Main

durable actor Main
  state Int = 0
  calls add
end

fn add(state: Int, _now: Time, amount: Int) : (Int, Int)
  (state + amount, state)
end

test "simulation lifecycle"
  sim = Actor.start_at(Main, Time.parse("2026-01-01T00:00:00Z") or stop "time")
  assert Actor.send(sim, Main.add, 3) == Ok(0)
  Actor.advance(sim, 1.minute)
  Actor.crash(sim)
  Actor.restart(sim)
  assert Actor.send(sim, Main.add, 5) == Ok(3)
end

fn main() : Int
  0
end
