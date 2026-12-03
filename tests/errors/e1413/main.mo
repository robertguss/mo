module Main

durable actor Main
  state Int = 0
  calls add
end

fn add(state: Int, _now: Time) : (Int, Bool)
  (state + 1, true)
end

fn plus(state: Int, amount: Int) : Int
  state + amount
end
