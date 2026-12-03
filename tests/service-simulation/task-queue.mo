module TaskQueue
expose TaskQueue, submit, lease
use JobQueue

durable actor TaskQueue
  state JobQueue.Queue = JobQueue.empty
  calls submit, lease
end

fn submit(state: JobQueue.Queue, _now: Time, payload: Text) : (JobQueue.Queue, Int)
  JobQueue.submit(state, payload)
end

fn lease(state: JobQueue.Queue, now: Time, length: Duration) : Result(
  (JobQueue.Queue, Option(JobQueue.Job)),
  JobQueue.QueueError
)
  JobQueue.lease(state, now, length)
end
