module Main

durable actor Main
  state List(Int) = []
  calls snapshots
  every 1.minute tick
end

fn snapshots(state: List(Int), _now: Time) : List(List(Int))
  [state]
end

fn tick(state: List(Int), _now: Time) : List(Int)
  state
end

test "handlers remain ordinary functions"
  now = Time.parse("2026-10-25T00:00:00Z") or stop "valid time"
  assert snapshots([3, 7], now) == [[3, 7]]
  assert tick([2, 9], now) == [2, 9]
end
