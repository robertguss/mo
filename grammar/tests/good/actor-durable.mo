module Counter

durable actor Counter
  state Int = 0
  calls count, add
  every 1.minute tick
end

fn tick(state: Int, _now: Time) : Int
  state
end
