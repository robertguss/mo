module Main

durable actor Main
  state Int = 0
  calls read
end

fn read(s: Int, _now: Time) : Int
  s
end

test "arity"
  sim = Actor.start(Main)
  Actor.restart(sim, 1)
end
