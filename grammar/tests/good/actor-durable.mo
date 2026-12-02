module Counter

durable actor Counter
  state Int = 0
  calls count, add
  every 1.minute tick
end

api
  port 8080
  actor counter: Counter

  mcp "/mcp"
    Counter.count
    Counter.add
  end
end

fn tick(state: Int, _now: Time) : Int
  state
end
