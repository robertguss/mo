module Main

durable actor Main
  state Int = 0
  calls read
end

fn read(s: Int, _now: Time) : Int
  s
end

fn helper(sim: Main)
  Actor.reset(sim)
end
