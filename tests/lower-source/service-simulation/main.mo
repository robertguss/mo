module Main
use Ticks{Ticks}
use Client

durable actor Main
  state Int = 0
  calls add, snapshot, reject, defect, busy
end

fn add(state: Int, _now: Time, amount: Int) : (Int, Int)
  (state + amount, state)
end

fn snapshot(state: Int, _now: Time) : List(Int)
  [state]
end

fn reject(_state: Int, _now: Time) : Result((Int, Int), Text)
  Error("application rejection")
end

fn defect(_state: Int, _now: Time) : (Int, Int)
  stop "tool defect"
end

fn busy(state: Int, _now: Time) : (Int, Int)
  while true
    Unit
  end
  (state, state)
end

fn helper(sim: Main) : Result(Int, SimulationError)
  examples
    helper(Actor.start_at(Main, t0)) == Ok(0)
  end

  Actor.send(sim, Main.add, 3)
end

t0 = Time.parse("2026-01-01T00:00:00Z") or stop "time"

test "a simulation can pass through a helper"
  sim = Actor.start_at(Main, t0)
  assert helper(sim) == Ok(0)
  Actor.crash(sim)
  Actor.advance(sim, 0.seconds)
  Actor.restart(sim)
  assert helper(sim) == Ok(3)
end

test "aliases see the same lifecycle and state; repeated crash is harmless"
  sim = Actor.start_at(Main, t0)
  alias = sim
  assert helper(alias) == Ok(0)
  Actor.crash(sim)
  Actor.crash(alias)
  assert helper(alias) == Error(ServiceDown)
  Actor.advance(alias, 5.minutes)
  Actor.restart(alias)
  assert helper(sim) == Ok(3)
end

test "application Error and read-only results do not consume failure windows"
  sim = Actor.start_at(Main, t0)
  assert helper(sim) == Ok(0)
  for _i in 0..20
    assert Actor.send(sim, Main.reject) == Ok(Error("application rejection"))
    assert Actor.send(sim, Main.snapshot) == Ok([3])
  end
  Actor.crash(sim)
  Actor.restart(sim)
  assert Actor.send(sim, Main.snapshot) == Ok([3])
end

test "D308 keeps state at internal restart and explicit restart resets its windows"
  sim = Actor.start_at(Main, t0)
  assert helper(sim) == Ok(0)
  for _i in 0..5
    assert Actor.send(sim, Main.defect) == Error(ToolFailed)
  end
  assert Actor.send(sim, Main.snapshot) == Ok([3])
  for _i in 0..10
    assert Actor.send(sim, Main.defect) == Error(ToolFailed)
  end
  assert helper(sim) == Error(ServiceDown)
  Actor.crash(sim)
  Actor.crash(sim)
  Actor.restart(sim)
  for _i in 0..5
    assert Actor.send(sim, Main.defect) == Error(ToolFailed)
  end
  assert helper(sim) == Ok(3)
end

test "work failure leaves the committed state unchanged"
  sim = Actor.start_at(Main, t0)
  assert helper(sim) == Ok(0)
  assert Actor.send(sim, Main.busy) == Error(ToolFailed)
  assert Actor.send(sim, Main.snapshot) == Ok([3])
end

test "recovery crosses the snapshot boundary"
  sim = Actor.start_at(Main, t0)
  for i in 0..103
    assert Actor.send(sim, Main.add, 7) == Ok(i * 7)
  end
  Actor.crash(sim)
  Actor.restart(sim)
  assert Actor.send(sim, Main.snapshot) == Ok([721])
end

test "every deadline runs at its time, with source-order ties and before send"
  sim = Actor.start_at(Ticks, t0)
  assert Actor.send(sim, Ticks.history) == Ok([(t0, 1), (t0, 2)])
  Actor.advance(sim, 0.seconds)
  assert Actor.send(sim, Ticks.history) == Ok([(t0, 1), (t0, 2)])
  Actor.advance(sim, 31.minutes)
  var expected = [(t0, 1), (t0, 2)]
  for i in 1..32
    expected = expected.append((t0 + i.minutes, 1))
    if i % 2 == 0
      expected = expected.append((t0 + i.minutes, 2))
    end
  end
  assert Client.history(sim) == Ok(expected)
  Actor.crash(sim)
  Actor.advance(sim, 2.minutes)
  Actor.restart(sim)
  expected = expected.append((t0 + 33.minutes, 1)).append((t0 + 33.minutes, 2))
  assert Actor.send(sim, Ticks.history) == Ok(expected)
end

test "ordinary runs in a simulation program still compare with Lean"
  assert 2 + 3 == 5
end

fn main() : Int
  0
end
