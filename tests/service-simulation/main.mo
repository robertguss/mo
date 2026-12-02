module Main
use TaskQueue{TaskQueue}
use JobQueue

t0 = Time.parse("2026-01-01T00:00:00Z") or stop "time"

test "an accepted job survives a crash through real log recovery"
  sim = Actor.start_at(TaskQueue, t0)
  accepted = Actor.send(sim, TaskQueue.submit, "deliver invoice")
  assert accepted is Ok(1)
  Actor.crash(sim)
  Actor.restart(sim)
  assert Actor.send(sim, TaskQueue.lease, 30.seconds) is Ok(Ok(Some(job))) and
    job.id == 1 and
    job.payload == "deliver invoice" and
    job.attempts == 1 and
    job.state == JobQueue.Leased(until: t0 + 30.seconds)
end

test "ignoring an accepted reply and retrying after recovery submits a second job"
  sim = Actor.start_at(TaskQueue, t0)
  _ignored = Actor.send(sim, TaskQueue.submit, "once?")
  Actor.crash(sim)
  Actor.restart(sim)
  assert Actor.send(sim, TaskQueue.submit, "once?") is Ok(2)
  for id in 1..3
    assert Actor.send(sim, TaskQueue.lease, 30.seconds) is Ok(Ok(Some(job))) and
      job.id == id and
      job.payload == "once?" and
      job.attempts == 1
  end
  assert Actor.send(sim, TaskQueue.lease, 30.seconds) is Ok(Ok(None))
end

fn main() : Int
  0
end
