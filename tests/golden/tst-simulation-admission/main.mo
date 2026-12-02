module Main

durable actor Main
  state Int = 7
  calls accept
end

fn accept(state: Int, _now: Time, _a: Text, _b: Text) : (Int, Int)
  (state + 1, state)
end

test "aggregate input is refused before admission"
  sim = Actor.start_at(Main, Time.parse("2026-01-01T00:00:00Z") or stop "time")
  large = "x".repeat(8388608)
  _reply = Actor.send(sim, Main.accept, large, large)
end
