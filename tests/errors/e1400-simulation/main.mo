module Main

durable actor Main
  state Int = 0
  calls add
end

fn add(state: Int, _now: Time, amount: Int) : (Int, Int)
  (state + amount, state)
end

fn echo(_sim: Main, n: Int) : Int
  promise "it gives n back"
    result == n
    allows _sim: Actor.start_at(Main, t0), n: 1, result: 1
    forbids _sim: Actor.start_at(Main, t0), n: 1, result: 2
  end

  n
end

t0 = Time.parse("2026-01-01T00:00:00Z") or stop "time"
