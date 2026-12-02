module Main

durable actor Main
  state Int = 0
  calls read
end

fn read(state: Int, _now: Time) : List(Int)
  [state]
end

fn make(at: Time) : Main
  Actor.start_at(Main, at)
end
