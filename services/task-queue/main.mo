## Mo's own task queue, served over MCP. Agents lease a task, check in while
## working, and report it done or failed. A change to anything compiled in,
## meaning this program, job-queue.mo, lib/ or the compiler's output, refuses the
## saved data of a running queue.
module Main
expose TaskQueue, JobFilter(..), Page(..), PageError(..), Stats(..), SubmitError(..), TaskError(..)
use HttpServer
use JobQueue{Queue, Job}
use Json
use Mcp
use Web

max_payload_bytes = 2048
max_jobs = 5000
max_page_jobs = 100
lease_length = 30.minutes
full_advice = "This limit counts every job ever submitted and never falls, so retrying cannot help. Tell a person."

durable actor TaskQueue
  state Queue = JobQueue.empty
  calls submit, lease, heartbeat, acknowledge, fail, list, stats
  every 1.minute expire

  promise
    ids(before).all?(fn(id) ids(after).contains?(id) end)
    JobQueue.jobs(before).all?(
      fn(job) not finished?(job) or JobQueue.jobs(after).contains?(job) end
    )
    JobQueue.jobs(after).all?(
      fn(job) job.state is JobQueue.Leased(until: until) implies until <= now + lease_length end
    )
  end

  promise on submit
    reply is Ok(id) implies
      JobQueue.jobs(after).contains?(
        Job(id: id, payload: payload, attempts: 0, state: JobQueue.Ready)
      )
    reply is Error(PayloadTooLarge(limit: limit, bytes: bytes)) implies
      limit == max_payload_bytes and bytes == payload.byte_count and bytes > limit
    reply is Error(QueueFull(limit: limit, advice: _)) implies
      limit == max_jobs and JobQueue.jobs(before).size >= limit
    reply is Ok(_) implies
      payload.byte_count <= max_payload_bytes and JobQueue.jobs(before).size < max_jobs
  end

  promise on lease
    reply is Ok(Some(job)) implies
      JobQueue.jobs(before).find(fn(old) old.state == JobQueue.Ready end) is Some(old) and
        job ==
          Job(
            id: old.id,
            payload: old.payload,
            attempts: old.attempts + 1,
            state: JobQueue.Leased(until: now + lease_length)
          ) and
        JobQueue.jobs(after).contains?(job)
    reply is Ok(None) implies JobQueue.jobs(before).all?(fn(old) old.state != JobQueue.Ready end)
  end

  promise on heartbeat
    reply is Ok(_) implies current?(before, now, id, attempt)
    reply is Ok(_) implies
      job_of(before, id) is Some(old) and
        JobQueue.jobs(after).contains?(
          Job(
            id: id,
            payload: old.payload,
            attempts: attempt,
            state: JobQueue.Leased(until: now + lease_length)
          )
        )
  end

  promise on acknowledge
    reply is Ok(_) implies current?(before, now, id, attempt)
    reply is Ok(_) implies
      job_of(before, id) is Some(old) and
        JobQueue.jobs(after).contains?(
          Job(id: id, payload: old.payload, attempts: attempt, state: JobQueue.Done)
        )
  end

  promise on fail
    reply is Ok(_) implies current?(before, now, id, attempt)
    reply is Ok(_) implies
      job_of(before, id) is Some(old) and
        JobQueue.jobs(after).contains?(
          Job(
            id: id,
            payload: old.payload,
            attempts: attempt,
            state: if attempt >= 3: JobQueue.Dead else: JobQueue.Ready
          )
        )
  end

  promise on stats
    reply.total == JobQueue.jobs(before).size
    reply.ready == matching(before, Ready, 0).size and
      reply.leased == matching(before, Leased, 0).size
    reply.done == matching(before, Done, 0).size and reply.dead == matching(before, Dead, 0).size
    reply.limit == max_jobs and reply.now == now
  end
end

struct App
  queue: TaskQueue
  env: Env
end

struct SubmitArgs
  payload: Text
end

struct JobLeaseArgs
  id: Int
  attempt: Int
end

struct ListArgs
  filter: JobFilter
  after: Int
  limit: Int
end

fn require_bearer(app: App, wctx: Web.Context, next: fn(App, Web.Context) : HttpServer.Response) : HttpServer
  .Response
  expected = app.env.get("QUEUE_TOKEN") or ""
  if expected.empty? or wctx.request.bearer_token != Some(expected)
    return HttpServer.response(
      401,
      [("Content-Type", "application/json")],
      "{\"error\":\"unauthorized\"}".bytes
    )
  end
  next(app, wctx)
end

fn build_mcp_server() : Mcp.Server(App)
  Mcp.server[App]("task-queue", "0.1.0").tool[App, SubmitArgs, Int, SubmitError](
    "submit",
    "Add a task and return its id",
    fn(app, args) app.queue.submit(args.payload) end
  ).tool_no_args[App, Json.Json, TaskError](
    "lease",
    "Lease the oldest ready task for 30 minutes",
    fn(app)
      case app.queue.lease
        Ok(Some(job)): Ok(Json.Object({"value": job.to_json}))
        Ok(None): Ok(Json.Object({"value": Json.Null}))
        Error(e): Error(e)
      end
    end
  ).tool[App, JobLeaseArgs, Unit, TaskError](
    "heartbeat",
    "Renew a leased task for 30 minutes",
    fn(app, args) app.queue.heartbeat(args.id, args.attempt) end
  ).tool[App, JobLeaseArgs, Unit, TaskError](
    "acknowledge",
    "Mark a leased task Done",
    fn(app, args) app.queue.acknowledge(args.id, args.attempt) end
  ).tool[App, JobLeaseArgs, Unit, TaskError](
    "fail",
    "Return a leased task to Ready or Dead on its third attempt",
    fn(app, args) app.queue.fail(args.id, args.attempt) end
  ).tool[App, ListArgs, Page, PageError](
    "list",
    "List jobs in id order with payloads",
    fn(app, args) app.queue.list(args.filter, args.after, args.limit) end
  ).tool_no_args[App, Stats, Text](
    "stats",
    "Count jobs in each state",
    fn(app) Ok(app.queue.stats) end
  )
end

fn build_router() : Web.Router(App)
  Web.new[App]().wrap(require_bearer).post("/mcp", Mcp.http_handler(build_mcp_server()))
end

fn main(http: HttpServer, procs: Processes, env: Env, queue: TaskQueue)
  host = env.get("MO_BIND") or "127.0.0.1"
  port = (env.get("MO_PORT") or "8080").to_int or 8080
  cfg = HttpServer.with_max_body(HttpServer.config(host, port), 10485760)
  listener = case HttpServer.listen(http, cfg)
    Ok(l): l
    Error(e): stop "could not listen: #{e}"
  end
  case Web.serve(build_router(), App(queue: queue, env: env), listener, procs)
    Ok(_): Unit
    Error(e): stop "server error: #{e}"
  end
end

enum SubmitError
  PayloadTooLarge(limit: Int, bytes: Int)
  QueueFull(limit: Int, advice: Text)
end

enum JobFilter
  AllJobs
  Ready
  Leased
  Done
  Dead
end

enum PageError
  BadPage(after: Int, limit: Int, max_limit: Int)
end

struct Page
  jobs: List(Job)
  next: Option(Int)
  now: Time
end

struct Stats
  total: Int
  ready: Int
  leased: Int
  done: Int
  dead: Int
  limit: Int
  now: Time
end

enum TaskError
  NoSuchJob(id: Int)
  NotLeased(id: Int)
  BadLease(milliseconds: Int)
end

fn wrap_queue_error(err: JobQueue.QueueError) : TaskError
  case err
    JobQueue.NoSuchJob(id: id): NoSuchJob(id: id)
    JobQueue.NotLeased(id: id): NotLeased(id: id)
    JobQueue.BadLease(length: length): BadLease(milliseconds: length.in_milliseconds)
  end
end

## Adds a task and returns its id. Every Int in this service, in arguments and
## replies, is a JSON integer.
## `payload` is free text handed to a worker unchanged, at most 2,048 bytes. Give
## a short brief and say where the rest is. It is kept for good and any token
## holder can read it, so keep secrets out.
## PayloadTooLarge gives the limit and the size sent: shorten it. HTTP 413 means
## the request body passed 10 MiB, so the payload never reached the queue:
## shorten it.
## QueueFull: the limit of 5,000 counts every job ever submitted, including Done
## and Dead, and never falls. Retrying cannot help, so tell a person.
## Not safe to retry blindly: a retry after a lost reply or store_failed makes a
## second job, so check `list` first.
## Never repeat a call that got handler_failed, work_limit or memory_limit. Five
## of those in 60 seconds restart the service, and three restarts stop it for
## everyone until a person starts it.
fn submit(queue: Queue, _now: Time, payload: Text) : Result((Queue, Int), SubmitError)
  examples
    submit(submitted(done_job, max_jobs - 1), t0, "x") ==
      Error(QueueFull(limit: max_jobs, advice: full_advice))
    submit(JobQueue.empty, t0, "x".repeat(max_payload_bytes + 1)) ==
      Error(PayloadTooLarge(limit: max_payload_bytes, bytes: max_payload_bytes + 1))
    submit(JobQueue.empty, t0, "x".repeat(max_payload_bytes)).map(fn(pair) pair.1 end) == Ok(1)
  end

  bytes = payload.byte_count
  return Error(PayloadTooLarge(limit: max_payload_bytes, bytes: bytes)) if bytes > max_payload_bytes
  return Error(QueueFull(limit: max_jobs, advice: full_advice)) if JobQueue.jobs(queue).size >=
    max_jobs
  Ok(JobQueue.submit(queue, payload))
end

## Leases the oldest ready task for 30 minutes and counts an attempt. Replies
## {"case":"None"} when nothing is ready, and nothing will notify you. To look
## without taking anything, use `list`. Wait a minute before calling this again.
## {"case":"Some","value":job} gives you the job. A job is {"id","payload",
## "attempts","state"}, and `state` is {"case":"Ready"}, {"case":"Leased","fields":
## {"until":time}}, {"case":"Done"} or {"case":"Dead"}. Pass `job.id` as `id` and
## `job.attempts` as `attempt` to the other tools, and keep both somewhere that
## survives losing your context: no tool tells you which job is yours. The lease ends at
## `job.state.fields.until`. Call `heartbeat` about every 10 minutes.
## If `job.attempts` is above 1, an earlier attempt ran and may have left partial
## work, so check before starting. The third attempt that fails or expires makes
## the job Dead for good; a coordinator re-submits it as a new job or tells a
## person.
## Never hold a lease while waiting on a person, such as for a PR review: the
## lease runs out and another worker repeats the task. Acknowledge at hand-off.
## Not safe to retry: after a lost reply the job stays held by nobody until the
## lease ends, and one attempt is spent.
## A tool's own refusal is {"error":{"kind":"application","value":{"case":...}}}.
## A runtime error is {"error":{"kind":"runtime","code":...,"message":...,
## "effect":...}}, where `effect` says what this call did to the queue: none,
## applied or unknown. It does not say whether a retry is safe.
## What to do about runtime errors, on every tool:
## - busy, rate_limited: wait, then retry.
## - invalid_arguments: fix the call; do not repeat it.
## - handler_failed, work_limit, memory_limit: never repeat the call, and tell a
##   person. Five of those in 60 seconds restart the service, and three restarts
##   stop it for everyone until a person starts it. With effect none, your lease
##   still ends when it did, so keep working inside it.
## - store_failed, or no reply at all: the outcome is unknown, so treat it as a
##   lost reply for that tool.
## - stopped: the service is down until a person starts it. Stop calling and keep
##   your id and attempt.
## - response_limit: on `list`, lower `limit`. On a tool that changes the queue,
##   the change was applied.
fn lease(queue: Queue, now: Time) : Result((Queue, Option(Job)), TaskError)
  JobQueue.lease(queue, now, lease_length).map_error(wrap_queue_error)
end

## Renews your lease for 30 minutes from now without counting an attempt. Call it
## about every 10 minutes while working, and before any step that may block for
## over 20 minutes. `id` is `job.id` and `attempt` is `job.attempts`. Safe to retry.
## NotLeased: read the job with `list`, using filter `"all_jobs"`, `after`
## id - 1 and `limit` 1, then compare. Done with your attempt: your acknowledge
## landed, so that is success. Ready or Leased with your attempt: your lease ran
## out, so stop. Dead: stop and report. More attempts than yours: a later attempt
## owns the job, so stop.
## NoSuchJob: the id is wrong; do not retry.
## Never repeat a call that got handler_failed, work_limit or memory_limit: it
## can stop the service for everyone.
fn heartbeat(queue: Queue, now: Time, id: Int, attempt: Int) : Result((Queue, Unit), TaskError)
  after = try JobQueue.heartbeat(queue, now, id, attempt).map_error(wrap_queue_error)
  Ok((after, Unit))
end

## Marks your leased job Done. A task ends at hand-off: acknowledge when your PR
## opens or your work is delivered, not after a person reviews it. `id` is
## `job.id` and `attempt` is `job.attempts`. Safe to retry.
## NotLeased does not mean your work failed: read the job with `list`, using
## filter `"all_jobs"`, `after` id - 1 and `limit` 1, then compare. Done
## with your attempt: your earlier acknowledge landed, so that is success. Ready
## or Leased with your attempt: your lease ran out, so stop and tell the
## coordinator what you delivered. Dead: stop and report. More attempts than
## yours: a later attempt owns the job, so stop and do not acknowledge.
## NoSuchJob: the id is wrong; do not retry.
## Never repeat a call that got handler_failed, work_limit or memory_limit: it
## can stop the service for everyone.
fn acknowledge(queue: Queue, now: Time, id: Int, attempt: Int) : Result((Queue, Unit), TaskError)
  after = try JobQueue.acknowledge(queue, now, id, attempt).map_error(wrap_queue_error)
  Ok((after, Unit))
end

## Gives your leased job back when you cannot finish it. It goes back to Ready,
## or to Dead on its third attempt, and a Dead job is never retried. The queue
## may hand the same job to the next `lease`. `id` is `job.id` and `attempt` is
## `job.attempts`. Safe to retry.
## NotLeased: read the job with `list`, using filter `"all_jobs"`, `after`
## id - 1 and `limit` 1, then compare. Done with your attempt: an earlier
## acknowledge landed. Ready or Leased with your attempt: your lease ran out or
## your earlier fail landed, so stop. Dead: stop and report. More attempts than
## yours: a later attempt owns the job, so stop.
## NoSuchJob: the id is wrong; do not retry.
## Never repeat a call that got handler_failed, work_limit or memory_limit: it
## can stop the service for everyone.
fn fail(queue: Queue, now: Time, id: Int, attempt: Int) : Result((Queue, Unit), TaskError)
  after = try JobQueue.fail(queue, now, id, attempt).map_error(wrap_queue_error)
  Ok((after, Unit))
end

## Reads jobs in id order with their payloads, and changes nothing. Safe to
## retry. It is the only way to see the queue, and nothing announces a dead job,
## so a coordinator should list Dead jobs at the start of each cycle.
## All three arguments are required. `filter` is {"case":"X"}, where X is AllJobs,
## Ready, Leased, Done or Dead. `after` is an id: jobs with larger ids are listed,
## so start at "0". `limit` is 1 to 100.
## The reply has `jobs`, `next` and `now`. A job is {"id","payload","attempts",
## "state"}, and `state` is {"case":"Ready"}, {"case":"Leased","fields":
## {"until":time}}, {"case":"Done"} or {"case":"Dead"}. `next` is {"case":"None"}
## on the last page; otherwise pass `next.value` as `after`. `now` is the service's
## clock, for reading each lease's `until`.
## To read one job, use filter {"case":"AllJobs"}, `after` id - 1 and `limit` 1.
## To count jobs without reading payloads, use `stats`.
## response_limit: lower `limit` and call again. A limit of 1 always fits.
## BadPage: fix the arguments.
## Never pass a job's id and attempts from here to `heartbeat`, `acknowledge` or
## `fail` unless `lease` gave that job to you.
## A dead job's only way back is `submit` with its payload, which makes a new job;
## name the old id in the new payload, because the dead record stays listed.
## Never repeat a call that got handler_failed, work_limit or memory_limit: it
## can stop the service for everyone.
fn list(queue: Queue, now: Time, filter: JobFilter, after: Int, limit: Int) : Result(
  Page,
  PageError
)
  promise
    (result is Error(_)) == (after < 0 or limit < 1 or limit > max_page_jobs)
    result is Ok(page) implies page.jobs == matching(queue, filter, after).take(limit)
    result is Ok(page) implies
      page.next == (
        if matching(queue, filter, after).size > limit: page.jobs.last.map(fn(job) job.id end) else: None
      )
    result is Ok(page) implies page.now == now
  end

  examples
    list(three_jobs, t0, AllJobs, 1, 1).map(fn(page) (ids_of(page.jobs), page.next) end) ==
      Ok(([2], Some(2)))
    list(three_jobs, t0, Done, 0, 100).map(fn(page) (ids_of(page.jobs), page.next) end) ==
      Ok(([1], None))
    list(three_jobs, t0, AllJobs, 0, 0) ==
      Error(BadPage(after: 0, limit: 0, max_limit: max_page_jobs))
  end

  if after < 0 or limit < 1 or limit > max_page_jobs
    return Error(BadPage(after: after, limit: limit, max_limit: max_page_jobs))
  end
  matching = JobQueue.jobs(queue).filter(fn(job) job.id > after and shown?(filter, job) end)
  page = matching.take(limit)
  next = if matching.size > limit: page.last.map(fn(job) job.id end) else: None
  Ok(Page(jobs: page, next: next, now: now))
end

## Counts the jobs in each state, and changes nothing. Safe to retry, and cheap:
## it returns no payloads. Every Int in the reply is a JSON string.
## `total` counts every job ever submitted, including Done and Dead, because jobs
## are never removed. `submit` refuses once `total` reaches `limit`, and that never
## changes, so tell a person when `total` gets close to `limit`.
## `leased` includes leases whose time has passed but that the one-minute expiry
## tick has not returned yet. `now` is the service's clock.
## A coordinator can call this at the start of each cycle, then list Dead jobs
## with `list` when `dead` has grown.
## Never repeat a call that got handler_failed, work_limit or memory_limit: it
## can stop the service for everyone.
fn stats(queue: Queue, now: Time) : Stats
  var ready = 0
  var leased = 0
  var done = 0
  var dead = 0
  for job in JobQueue.jobs(queue)
    case job.state
      JobQueue.Ready: ready += 1
      JobQueue.Leased(until: _): leased += 1
      JobQueue.Done: done += 1
      JobQueue.Dead: dead += 1
    end
  end
  total = ready + leased + done + dead
  Stats(
    total: total,
    ready: ready,
    leased: leased,
    done: done,
    dead: dead,
    limit: max_jobs,
    now: now
  )
end

fn expire(queue: Queue, now: Time) : Queue
  examples
    expire(leased_job, t0 + lease_length - 1.second) == leased_job
    JobQueue.jobs(expire(leased_job, t0 + lease_length)) == [
      Job(id: 1, payload: "x", attempts: 1, state: JobQueue.Ready)
    ]
  end

  JobQueue.expire(queue, now)
end

fn shown?(filter: JobFilter, job: Job) : Bool
  case filter
    AllJobs: true
    Ready: job.state == JobQueue.Ready
    Leased: job.state is JobQueue.Leased(until: _)
    Done: job.state == JobQueue.Done
    Dead: job.state == JobQueue.Dead
  end
end

fn ids(queue: Queue) : List(Int)
  JobQueue.jobs(queue).map(fn(job) job.id end)
end

fn finished?(job: Job) : Bool
  job.state == JobQueue.Done or job.state == JobQueue.Dead
end

t0 = Time.parse("2026-10-12T09:00:00Z") or stop "the time is written correctly"
leased_job = case JobQueue.lease(JobQueue.submit(JobQueue.empty, "x").0, t0, lease_length)
  Ok((queue, _)): queue
  Error(_): stop "a ready job can be leased"
end
done_job = case JobQueue.acknowledge(leased_job, t0, 1, 1)
  Ok(queue): queue
  Error(_): stop "a leased job can be acknowledged"
end
three_jobs = submitted(done_job, 2)

fn submitted(queue: Queue, count: Int) : Queue
  var after = queue
  for _ in 0..count
    after = JobQueue.submit(after, "x").0
  end
  after
end

fn ids_of(jobs: List(Job)) : List(Int)
  jobs.map(fn(job) job.id end)
end

fn job_of(queue: Queue, id: Int) : Option(Job)
  JobQueue.jobs(queue).find(fn(job) job.id == id end)
end

fn current?(queue: Queue, now: Time, id: Int, attempt: Int) : Bool
  examples
    current?(leased_job, t0 + lease_length - 1.second, 1, 1)
    not current?(leased_job, t0 + lease_length, 1, 1)
  end

  job_of(queue, id) is Some(job) and
    job.attempts == attempt and
    job.state is JobQueue.Leased(until: until) and
    until > now
end

fn matching(queue: Queue, filter: JobFilter, after: Int) : List(Job)
  examples
    ids_of(matching(three_jobs, AllJobs, 1)) == [2, 3]
  end

  JobQueue.jobs(queue).filter(fn(job) job.id > after and wanted?(filter, job) end)
end

fn wanted?(filter: JobFilter, job: Job) : Bool
  case filter
    AllJobs: true
    Ready: job.state == JobQueue.Ready
    Leased: job.state is JobQueue.Leased(until: _)
    Done: job.state == JobQueue.Done
    Dead: job.state == JobQueue.Dead
  end
end
