## The small queue's own simulation tests. None counts a dead job, so they pass
## despite the deliberate defect in `stats`.
module QueueTests
use Main{TaskQueue, JobFilter, Page, Stats}
use JobQueue{Job}

t0 = Time.parse("2026-01-01T00:00:00Z") or stop "time"

fn submit(sim: TaskQueue, payload: Text) : Int
  return id if sim.submit(payload) is Ok(id)
  stop "submit was refused"
end

fn lease(sim: TaskQueue) : Job
  return job if sim.lease is Ok(Some(job))
  stop "nothing was leased"
end

fn page(sim: TaskQueue, filter: JobFilter) : Page
  return found if sim.list(filter, 0, 100) is Ok(found)
  stop "list was refused"
end

test "a job goes from submitted to done, and stats counts it"
  sim = Actor.start_at(TaskQueue, t0)
  id = submit(sim, "write the runbook")
  taken = lease(sim)
  assert taken.id == id
  assert sim.acknowledge(id, 1) is Ok(_)
  assert page(sim, Done).jobs.map(fn(job) job.id end) == [id]
  assert sim.stats == Stats(total: 1, ready: 0, leased: 0, done: 1, dead: 0, limit: 5000, now: t0)
end

test "three failed attempts make a job dead"
  sim = Actor.start_at(TaskQueue, t0)
  id = submit(sim, "broken")
  for attempt in 1..4
    assert lease(sim).attempts == attempt
    assert sim.fail(id, attempt) is Ok(_)
  end
  assert page(sim, Dead).jobs.map(fn(job) job.id end) == [id]
end
