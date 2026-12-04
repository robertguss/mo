module FixtureSteps
expose replay
use Main{TaskQueue}
use JobQueue{Job}

fn submit(sim: TaskQueue, payload: Text) : Unit
  return Unit if sim.submit(payload) is Ok(_)
  stop "a fixture submit was refused"
end

fn lease(sim: TaskQueue) : Job
  return job if sim.lease is Ok(Some(job))
  stop "a fixture lease found no ready job"
end

fn acknowledge(sim: TaskQueue, job: Job) : Unit
  return Unit if sim.acknowledge(job.id, job.attempts) is Ok(_)
  stop "a fixture acknowledge was refused"
end

fn fail(sim: TaskQueue, job: Job) : Unit
  return Unit if sim.fail(job.id, job.attempts) is Ok(_)
  stop "a fixture fail was refused"
end

fn heartbeat(sim: TaskQueue, job: Job) : Unit
  return Unit if sim.heartbeat(job.id, job.attempts) is Ok(_)
  stop "a fixture heartbeat was refused"
end

fn replay(sim: TaskQueue, advance: fn(Duration) : Unit) : Unit
  for n in 1..5
    submit(sim, "toy brief #{n}")
  end
  submit(sim, "toy brief 1")
  taken_1 = lease(sim)
  fail(sim, taken_1)
  taken_2 = lease(sim)
  fail(sim, taken_2)
  taken_3 = lease(sim)
  fail(sim, taken_3)
  taken_4 = lease(sim)
  acknowledge(sim, taken_4)
  advance(1.second)
  Unit
end
