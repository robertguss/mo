## Two services in one program, for the recovery checker: each gets its own check.
module Main
use Tally

durable actor Main
  state Int = 0
  calls add, total
end

fn add(state: Int, _now: Time, n: Bool) : (Int, Int)
  next = if n: state + Tally.step else: state
  (next, next)
end

fn total(state: Int, _now: Time) : List(Int)
  [state]
end
