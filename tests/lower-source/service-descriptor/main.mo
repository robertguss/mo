module Main

initial = 7

durable actor Main
  state Int = identity(initial)
  calls snapshot
  every 2.minutes tick
end

fn identity(value: T) : T
  value
end

fn snapshot(state: Int, _now: Time) : List(Int)
  [state]
end

fn tick(state: Int, _now: Time) : Int
  state + 1
end

fn main() : Int
  19
end
