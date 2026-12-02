module Main

durable actor Main
  state List(Int) = stop "the start value stops before any restart"
  calls snapshots
end

fn snapshots(state: List(Int), _now: Time) : List(List(Int))
  [state]
end
