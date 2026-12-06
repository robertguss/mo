module Jobs
expose JobRecord(..),
JobError(..),
WorkerConfig(..),
schema_sql,
init_schema,
backoff_seconds,
enqueue,
enqueue_at,
claim_next,
complete,
fail_or_retry,
requeue_stale_running,
list_recent,
drain_once,
start_worker,
stop_worker
use Audit
use Json
use Process
use Supervisor

default_queue = "default"
default_max_attempts = 5

## One durable row decoded from `arvo_jobs` (derives `Json` and `Sqlite.decode[JobRecord]`).
struct JobRecord
  id: Text
  queue: Text
  job_name: Text
  payload_json: Text
  state: Text
  attempts: Int
  max_attempts: Int
  run_at: Text
  locked_at: Option(Text)
  last_error: Option(Text)
  created_at: Text
  updated_at: Text
end

## Errors arising when claiming or listing `arvo_jobs` rows.
enum JobError
  Sql(SqliteError)
  Decode(Sqlite.SqliteDecodeError)
end

table_ddl = "CREATE TABLE IF NOT EXISTS arvo_jobs (id TEXT PRIMARY KEY, queue TEXT NOT NULL DEFAULT 'default', job_name TEXT NOT NULL, payload_json TEXT NOT NULL, state TEXT NOT NULL CHECK (state IN ('pending', 'running', 'completed', 'failed')), attempts INTEGER NOT NULL DEFAULT 0, max_attempts INTEGER NOT NULL DEFAULT 5, run_at TEXT NOT NULL, locked_at TEXT, last_error TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL) STRICT"
index_ddl = "CREATE INDEX IF NOT EXISTS arvo_jobs_ready ON arvo_jobs (state, run_at)"
select_cols = "id, queue, job_name, payload_json, state, attempts, max_attempts, run_at, locked_at, last_error, created_at, updated_at"

## DDL creating `arvo_jobs` and its `(state, run_at)` readiness index (ready for `Arvo.Migrations`).
fn schema_sql() : Text
  "#{table_ddl};\n#{index_ddl};"
end

## Ensures `arvo_jobs` and `arvo_jobs_ready` exist on `db`.
fn init_schema(db: Sqlite.Database) : Result(Unit, SqliteError)
  try db.run(table_ddl, [])
  db.run(index_ddl, [])
end

## Formats `Time` as fixed-width 27-byte UTC RFC 3339 (`YYYY-MM-DDTHH:MM:SS.ffffffZ`)
## so SQLite `TEXT` index ordering matches exact microsecond chronological order.
fn format_utc_iso(t: Time) : Text
  raw = t.to_text
  base = raw.drop_suffix("Z") or raw
  parts = base.split(".")
  return "#{base}.000000Z" if parts.size == 1
  whole = parts.first or base
  frac = parts.get(1) or ""
  zeros = if frac.byte_count < 6: "0".repeat(6 - frac.byte_count) else: ""
  "#{whole}.#{frac}#{zeros}Z"
end

## Computes exponential retry delay `15 * 4^(attempts - 1)` in seconds, clamped to `15..3600`.
fn backoff_seconds(attempts: Int) : Int
  promise "backoff delay is positive and bounded between 15 and 3600 seconds"
    result >= 15 and result <= 3600
    (attempts >= 5) implies (result == 3600)
  end

  examples
    backoff_seconds(0) == 15
    backoff_seconds(1) == 15
    backoff_seconds(2) == 60
    backoff_seconds(3) == 240
    backoff_seconds(4) == 960
    backoff_seconds(5) == 3600
    backoff_seconds(50) == 3600
  end

  var delay = 15
  var step = 1
  while step < attempts and delay < 3600
    next = delay * 4
    delay = if next > 3600: 3600 else: next
    step += 1
  end
  delay
end

## Enqueues an immediate `'pending'` job on the `'default'` queue without opening a nested transaction,
## so callers can enqueue inside `Sqlite.transaction` alongside domain writes.
fn enqueue(db: Sqlite.Database, rng: SecureRandom, clock: Clock, job_name: Text, payload: Json) : Result(
  Text,
  SqliteError
)
  enqueue_at(db, rng, clock, default_queue, job_name, payload, clock.now, default_max_attempts)
end

## Enqueues a `'pending'` job scheduled for `run_at` on `queue` with `max_attempts` (clamped >= 1).
fn enqueue_at(
  db: Sqlite.Database,
  rng: SecureRandom,
  clock: Clock,
  queue: Text,
  job_name: Text,
  payload: Json,
  run_at: Time,
  max_attempts: Int
) : Result(Text, SqliteError)
  job_id = Audit.generate_id(rng, clock)
  now_iso = format_utc_iso(clock.now)
  run_iso = format_utc_iso(run_at)
  eff_queue = if queue.empty?: default_queue else: queue
  eff_max = if max_attempts < 1: 1 else: max_attempts
  _ins = try db.execute(
    "INSERT INTO arvo_jobs (id, queue, job_name, payload_json, state, attempts, max_attempts, run_at, locked_at, last_error, created_at, updated_at) VALUES (?, ?, ?, ?, 'pending', 0, ?, ?, NULL, NULL, ?, ?)",
    [
      Sqlite.String(job_id),
      Sqlite.String(eff_queue),
      Sqlite.String(job_name),
      Sqlite.String(payload.to_text),
      Sqlite.Integer(eff_max),
      Sqlite.String(run_iso),
      Sqlite.String(now_iso),
      Sqlite.String(now_iso)
    ]
  )
  Ok(job_id)
end

fn claim_due_in_tx(tx_db: Sqlite.Database, now_iso: Text, names_opt: Option(List(Text))) : Result(
  Option(JobRecord),
  JobError
)
  rows = case names_opt
    Some(names):
      return Ok(None) if names.empty?
      placeholders = names.map(fn(_) "?" end).join(", ")
      params = [Sqlite.String(now_iso)].concat(names.map(fn(n) Sqlite.String(n) end))
      try tx_db.query(
        "SELECT #{select_cols} FROM arvo_jobs WHERE state = 'pending' AND run_at <= ? AND job_name IN (#{placeholders}) ORDER BY run_at ASC, id ASC LIMIT 1",
        params
      ).map_error(fn(e) Sql(e) end)
    None: try tx_db.query(
      "SELECT #{select_cols} FROM arvo_jobs WHERE state = 'pending' AND run_at <= ? ORDER BY run_at ASC, id ASC LIMIT 1",
      [Sqlite.String(now_iso)]
    ).map_error(fn(e) Sql(e) end)
  end
  maybe_job = try Sqlite.decode_optional[JobRecord](rows).map_error(fn(e) Decode(e) end)
  job = case maybe_job
    Some(j): j
    None: return Ok(None)
  end
  next_attempts = job.attempts + 1
  _upd = try tx_db.execute(
    "UPDATE arvo_jobs SET state = 'running', attempts = ?, locked_at = ?, updated_at = ? WHERE id = ?",
    [
      Sqlite.Integer(next_attempts),
      Sqlite.String(now_iso),
      Sqlite.String(now_iso),
      Sqlite.String(job.id)
    ]
  ).map_error(fn(e) Sql(e) end)
  var claimed = job
  claimed.state = "running"
  claimed.attempts = next_attempts
  claimed.locked_at = Some(now_iso)
  claimed.updated_at = now_iso
  Ok(Some(claimed))
end

## Atomically claims the oldest due `'pending'` job whose `job_name` is in `job_names` (`BEGIN IMMEDIATE`).
fn claim_next(db: Sqlite.Database, clock: Clock, job_names: List(Text)) : Result(
  Option(JobRecord),
  JobError
)
  return Ok(None) if job_names.empty?
  now_iso = format_utc_iso(clock.now)
  Sqlite.transaction(
    db,
    fn(tx_db) claim_due_in_tx(tx_db, now_iso, Some(job_names)) end,
    fn(e) Sql(e) end
  )
end

fn finish_claim_filter(job_id: Text, claim: Option(Int)) : (Text, List(Sqlite.Value))
  case claim
    Some(attempt): (
      "id = ? AND state = 'running' AND attempts = ?",
      [Sqlite.String(job_id), Sqlite.Integer(attempt)]
    )
    None: ("id = ?", [Sqlite.String(job_id)])
  end
end

fn complete_at(db: Sqlite.Database, now: Time, job_id: Text, claim: Option(Int)) : Result(
  Unit,
  SqliteError
)
  now_iso = format_utc_iso(now)
  (predicate, params) = finish_claim_filter(job_id, claim)
  _upd = try db.execute(
    "UPDATE arvo_jobs SET state = 'completed', locked_at = NULL, updated_at = ? WHERE #{predicate}",
    [Sqlite.String(now_iso)].concat(params)
  )
  Ok(Unit)
end

## Marks `job_id` as `'completed'` and clears `locked_at`.
fn complete(db: Sqlite.Database, clock: Clock, job_id: Text) : Result(Unit, SqliteError)
  complete_at(db, clock.now, job_id, None)
end

fn fail_or_retry_at(
  db: Sqlite.Database,
  now: Time,
  job_id: Text,
  attempts: Int,
  max_attempts: Int,
  error_msg: Text,
  claim: Option(Int)
) : Result(Unit, SqliteError)
  now_iso = format_utc_iso(now)
  (predicate, params) = finish_claim_filter(job_id, claim)
  if attempts < max_attempts
    next_run_iso = format_utc_iso(now + backoff_seconds(attempts).seconds)
    _upd = try db.execute(
      "UPDATE arvo_jobs SET state = 'pending', run_at = ?, locked_at = NULL, last_error = ?, updated_at = ? WHERE #{predicate}",
      [Sqlite.String(next_run_iso), Sqlite.String(error_msg), Sqlite.String(now_iso)].concat(params)
    )
    return Ok(Unit)
  end
  _upd = try db.execute(
    "UPDATE arvo_jobs SET state = 'failed', locked_at = NULL, last_error = ?, updated_at = ? WHERE #{predicate}",
    [Sqlite.String(error_msg), Sqlite.String(now_iso)].concat(params)
  )
  Ok(Unit)
end

## Transitions `job_id` back to `'pending'` with exponential backoff when `attempts < max_attempts`,
## or marks it terminal `'failed'` otherwise.
fn fail_or_retry(
  db: Sqlite.Database,
  clock: Clock,
  job_id: Text,
  attempts: Int,
  max_attempts: Int,
  error_msg: Text
) : Result(Unit, SqliteError)
  fail_or_retry_at(db, clock.now, job_id, attempts, max_attempts, error_msg, None)
end

## Atomically claims at most one due `'pending'` job and runs `handler(job, context)`.
## Pass capabilities the handler needs in `context`, or pass `Unit` if it needs none.
## Completes or schedules retry/failure only if that attempt still owns the claim.
## Returns `Ok(true)` if a job ran, or `Ok(false)` when empty.
fn drain_once(
  db: Sqlite.Database,
  clock: Clock,
  context: T,
  handler: fn(JobRecord, T) : Result(Unit, Text)
) : Result(Bool, SqliteError)
  now_iso = format_utc_iso(clock.now)
  claimed = case Sqlite.transaction(
    db,
    fn(tx_db) claim_due_in_tx(tx_db, now_iso, None) end,
    fn(e) Sql(e) end
  )
    Ok(v): v
    Error(Sql(e)): return Error(e)
    Error(Decode(de)): return Error(Sqlite.SqlFailed(message: de.to_text))
  end
  job = case claimed
    Some(j): j
    None: return Ok(false)
  end
  case handler(job, context)
    Ok(_):
      try complete_at(db, clock.now, job.id, Some(job.attempts))
      Ok(true)
    Error(msg):
      try fail_or_retry_at(
        db,
        clock.now,
        job.id,
        job.attempts,
        job.max_attempts,
        msg,
        Some(job.attempts)
      )
      Ok(true)
  end
end

## Requeues orphaned `'running'` jobs whose `locked_at` is missing or at least `stale_seconds` old.
fn requeue_stale_running(db: Sqlite.Database, clock: Clock, stale_seconds: Int) : Result(
  Int,
  SqliteError
)
  clamped = if stale_seconds < 0: 0 else: stale_seconds
  now = clock.now
  now_iso = format_utc_iso(now)
  cutoff_iso = format_utc_iso(now - clamped.seconds)
  exec = try db.execute(
    "UPDATE arvo_jobs SET state = 'pending', locked_at = NULL, updated_at = ? WHERE state = 'running' AND (locked_at IS NULL OR locked_at <= ?)",
    [Sqlite.String(now_iso), Sqlite.String(cutoff_iso)]
  )
  Ok(exec.changes)
end

fn list_recent(db: Sqlite.Database, limit: Int) : Result(List(JobRecord), JobError)
  return Ok([]) if limit <= 0
  rows = try db.query(
    "SELECT #{select_cols} FROM arvo_jobs ORDER BY created_at DESC, id DESC LIMIT ?",
    [Sqlite.Integer(limit)]
  ).map_error(fn(e) Sql(e) end)
  Sqlite.decode[JobRecord](rows).map_error(fn(e) Decode(e) end)
end

struct WorkerConfig(C)
  sql: Sqlite
  db_path: Text
  clock: Clock
  poll_interval: Duration
  stale_after_seconds: Int
  context: C
  handler: fn(JobRecord, C) : Result(Unit, Text)
end

fn ignore_job_res[T, E](res: Result(T, E)) : Unit
  case res
    Ok(_): Unit
    Error(_): Unit
  end
end

fn durable_worker_loop[C](cfg: WorkerConfig(C), inbox: Mailbox(Unit)) : Unit
  db = case cfg.sql.open(cfg.db_path)
    Ok(d): d
    Error(_):
      inbox.close
      return Unit
  end
  ignore_job_res(requeue_stale_running(db, cfg.clock, cfg.stale_after_seconds))
  var running = true
  while running
    var batch = 0
    while batch < 64
      case drain_once(db, cfg.clock, cfg.context, cfg.handler)
        Ok(true): batch += 1
        Ok(false) | Error(_): break
      end
    end
    case inbox.receive(cfg.poll_interval)
      Ok(Unit) | Error(Process.Closed): running = false
      Error(Process.TimedOut): Unit
    end
  end
  inbox.close
end

fn start_worker[C](processes: Processes, cfg: WorkerConfig(C)) : Result(
  Pid(Supervisor.Msg),
  Process.SpawnError
)
  child_spec = Supervisor.child[WorkerConfig(C)](
    "arvo-jobs-worker",
    Supervisor.Permanent,
    2.seconds,
    fn(procs, worker_cfg)
      pid = try Process.spawn[Unit](
        procs,
        fn(mb)
          durable_worker_loop(worker_cfg, mb)
        end
      )
      Ok(pid.id)
    end
  )
  sup_spec = Supervisor.spec[WorkerConfig(C)](Supervisor.OneForOne, 16, 10.seconds, [child_spec])
  Supervisor.start[WorkerConfig(C)](processes, cfg, sup_spec)
end

fn stop_worker(supervisor: Pid(Supervisor.Msg)) : Unit
  ignore_job_res(supervisor.send(Supervisor.Shutdown))
end

test "enqueue, transactional rollback, FIFO claim_next, backoff retry, terminal failed, and stale recovery"
  sql = Sqlite.in_memory()
  assert sql.open("jobs.db") is Ok(db)
  assert init_schema(db) == Ok(Unit)
  assert schema_sql().contains?("CREATE TABLE IF NOT EXISTS arvo_jobs")
  assert schema_sql().contains?("arvo_jobs_ready")

  assert db.run("CREATE TABLE domain_items (name TEXT NOT NULL) STRICT", []) == Ok(Unit)
  rng = SecureRandom.seeded(42)
  t0 = Time.parse("2026-11-22T06:00:00Z") or stop "valid t0"
  c0 = Clock.fixed(t0)

  # Transactional rollback: enqueue inside a failing transaction leaves zero jobs and zero domain rows
  tx_res = Sqlite.transaction[Unit, Text](
    db,
    fn(tx_db)
      try tx_db.run("INSERT INTO domain_items (name) VALUES ('draft')", []).map_error(
        fn(e) "#{e}" end
      )
      _jid = try enqueue(tx_db, rng, c0, "csv.import", Json.Object({"rows": Json.int(3)})).map_error(
        fn(e) "#{e}" end
      )
      Error("abort domain write")
    end,
    fn(e) "#{e}" end
  )
  assert tx_res == Error("abort domain write")
  assert list_recent(db, 10) == Ok([])
  assert db.query("SELECT name FROM domain_items", []) ==
    Ok(Sqlite.Rows(columns: ["name"], rows: []))

  # Enqueue two due jobs + one future job + one unregistered job
  assert enqueue(db, rng, c0, "csv.import", Json.Object({"batch": Json.int(1)})) is Ok(id1)
  c1 = Clock.fixed(t0 + 500.milliseconds)
  assert enqueue(db, rng, c1, "csv.import", Json.Object({"batch": Json.int(2)})) is Ok(id2)
  assert enqueue_at(db, rng, c1, "sync", "mercury.sync", Json.Null, t0 + 10.minutes, 2) is
    Ok(id_future)
  assert enqueue(db, rng, c1, "other.job", Json.Null) is Ok(_id_other)

  # Empty filter claims nothing
  assert claim_next(db, c1, []) == Ok(None)

  # FIFO claim_next claims id1 first (including sub-second run_at ordering)
  assert claim_next(db, c1, ["csv.import", "mercury.sync"]) is Ok(Some(j1))
  assert j1.id == id1
  assert j1.state == "running"
  assert j1.attempts == 1
  assert j1.payload_json == "{\"batch\":1}"
  assert j1.locked_at is Some(_)

  # Second claim gets id2 while id1 is running and id_future is not yet due
  assert claim_next(db, c1, ["csv.import", "mercury.sync"]) is Ok(Some(j2))
  assert j2.id == id2
  assert j2.attempts == 1
  assert claim_next(db, c1, ["csv.import", "mercury.sync"]) == Ok(None)

  # Complete id1
  assert complete(db, c1, id1) == Ok(Unit)

  # Retry id2 on error: attempts=1 < max_attempts=5 -> pending at t1 + 15s
  assert fail_or_retry(db, c1, id2, j2.attempts, j2.max_attempts, "temporary timeout") == Ok(Unit)
  assert claim_next(db, Clock.fixed(t0 + 10.seconds), ["csv.import"]) == Ok(None)
  c_after_backoff = Clock.fixed(t0 + 16.seconds)
  assert claim_next(db, c_after_backoff, ["csv.import"]) is Ok(Some(j2_retry))
  assert j2_retry.id == id2
  assert j2_retry.attempts == 2
  assert j2_retry.last_error == Some("temporary timeout")

  # Stale running recovery: after 6 minutes, j2_retry is requeued to pending
  c_stale = Clock.fixed(t0 + 7.minutes)
  assert requeue_stale_running(db, c_stale, 300) == Ok(1)
  assert requeue_stale_running(db, c_stale, 300) == Ok(0)

  # Advance past 10m so id_future (max_attempts = 2) becomes due; fail twice -> terminal 'failed'
  c_due = Clock.fixed(t0 + 11.minutes)
  assert claim_next(db, c_due, ["mercury.sync"]) is Ok(Some(jf1))
  assert jf1.id == id_future
  assert jf1.attempts == 1
  assert fail_or_retry(db, c_due, jf1.id, jf1.attempts, jf1.max_attempts, "502 bad gateway") ==
    Ok(Unit)

  c_due2 = Clock.fixed(t0 + 12.minutes)
  assert claim_next(db, c_due2, ["mercury.sync"]) is Ok(Some(jf2))
  assert jf2.attempts == 2
  assert fail_or_retry(db, c_due2, jf2.id, jf2.attempts, jf2.max_attempts, "502 again") == Ok(Unit)
  assert claim_next(db, Clock.fixed(t0 + 3.hours), ["mercury.sync"]) == Ok(None)

  assert list_recent(db, 10) is Ok(recent)
  assert recent.size == 4
  failed_rec = recent.find(fn(r) r.id == id_future end) or stop "id_future present"
  assert failed_rec.state == "failed"
  assert failed_rec.attempts == 2
  assert failed_rec.last_error == Some("502 again")
  assert failed_rec.to_json.text_at("state") == Some("failed")

  # drain_once: empty, future-scheduled, completion, backoff retry, and terminal failure
  assert sql.open("drain.db") is Ok(drain_db)
  assert init_schema(drain_db) == Ok(Unit)
  d0 = t0 + 2.hours
  dc = Clock.fixed(d0)
  assert drain_once(drain_db, Clock.fixed(d0), Unit, fn(_, _) Ok(Unit) end) == Ok(false)

  assert enqueue_at(
    drain_db,
    rng,
    dc,
    default_queue,
    "later.task",
    Json.Object({"n": Json.int(9)}),
    d0 + 5.minutes,
    2
  ) is
    Ok(d_future_id)
  assert drain_once(drain_db, Clock.fixed(d0), Unit, fn(_, _) Ok(Unit) end) == Ok(false)

  assert enqueue_at(
    drain_db,
    rng,
    dc,
    default_queue,
    "ok.task",
    Json.Object({"n": Json.int(1)}),
    d0,
    2
  ) is
    Ok(d_ok_id)
  assert enqueue_at(
    drain_db,
    rng,
    dc,
    default_queue,
    "flaky.task",
    Json.Object({"n": Json.int(2)}),
    d0 + 1.second,
    2
  ) is
    Ok(d_flaky_id)

  d_work = d0 + 2.seconds
  assert drain_once(
    drain_db,
    Clock.fixed(d_work),
    Unit,
    fn(j, _)
      return Ok(Unit) if j.job_name == "ok.task"
      Error("unexpected")
    end
  ) ==
    Ok(true)
  assert drain_once(
    drain_db,
    Clock.fixed(d_work),
    Unit,
    fn(j, _)
      Error("boom #{j.attempts}")
    end
  ) ==
    Ok(true)
  # Backoff from attempt 1 = 15s, so +5s is not yet due
  assert drain_once(drain_db, Clock.fixed(d_work + 5.seconds), Unit, fn(_, _) Ok(Unit) end) ==
    Ok(false)
  # Past 15s backoff, attempt 2 fails terminally (max_attempts = 2)
  assert drain_once(
    drain_db,
    Clock.fixed(d_work + 16.seconds),
    Unit,
    fn(j, _)
      Error("boom #{j.attempts}")
    end
  ) ==
    Ok(true)
  assert drain_once(drain_db, Clock.fixed(d_work + 20.seconds), Unit, fn(_, _) Ok(Unit) end) ==
    Ok(false)

  # A late failure must not put a newer completed attempt back in the queue.
  assert enqueue(drain_db, rng, dc, "retry.race", Json.Null) is Ok(raced_id)
  assert drain_once(
    drain_db,
    dc,
    (drain_db, dc),
    fn(_, ctx)
      assert requeue_stale_running(ctx.0, ctx.1, 0) == Ok(1)
      assert drain_once(ctx.0, ctx.1, Unit, fn(_, _) Ok(Unit) end) == Ok(true)
      Error("late failure")
    end
  ) ==
    Ok(true)

  assert list_recent(drain_db, 10) is Ok(d_recs)
  raced = d_recs.find(fn(r) r.id == raced_id end) or stop "raced job missing"
  assert raced.state == "completed"
  assert raced.attempts == 2
  ok_rec = d_recs.find(fn(r) r.id == d_ok_id end) or stop "ok_rec missing"
  assert ok_rec.state == "completed"
  assert ok_rec.attempts == 1
  flaky_rec = d_recs.find(fn(r) r.id == d_flaky_id end) or stop "flaky_rec missing"
  assert flaky_rec.state == "failed"
  assert flaky_rec.attempts == 2
  assert flaky_rec.last_error == Some("boom 2")
  fut_rec = d_recs.find(fn(r) r.id == d_future_id end) or stop "fut_rec missing"
  assert fut_rec.state == "pending"
  assert fut_rec.attempts == 0

  assert drain_once(
    drain_db,
    Clock.fixed(d0 + 6.minutes),
    Unit,
    fn(j, _)
      return Ok(Unit) if j.job_name == "later.task"
      Error("unexpected")
    end
  ) ==
    Ok(true)
  assert drain_once(drain_db, Clock.fixed(d0 + 6.minutes), Unit, fn(_, _) Ok(Unit) end) == Ok(false)
end

test "supervised durable SQLite job worker drains jobs and recovers after worker crash"
  procs = Processes.simulated(13)
  sql = Sqlite.in_memory()
  db = sql.open("sup-jobs.db") or stop "open"
  assert init_schema(db) == Ok(Unit)
  rng = SecureRandom.seeded(9)
  t0 = Time.parse("2026-12-06T10:00:00Z") or stop "t0"
  clock = Clock.fixed(t0)

  assert enqueue(db, rng, clock, "crash.once", Json.Object({"n": Json.int(1)})) is Ok(crash_id)
  assert enqueue(db, rng, clock, "ok.job", Json.Object({"n": Json.int(2)})) is Ok(ok_id)

  (done_pid, done_mb) = Processes.open_mailbox[Text](procs, 8) or stop "mb"
  cfg = WorkerConfig(
    sql: sql,
    db_path: "sup-jobs.db",
    clock: clock,
    poll_interval: 10.milliseconds,
    stale_after_seconds: 0,
    context: done_pid,
    handler: fn(job, sink)
      if job.job_name == "crash.once" and job.attempts == 1
        stop "worker crashed mid-job"
      end
      ignore_job_res(sink.send(job.id))
      Ok(Unit)
    end
  )
  sup = start_worker[Pid(Text)](procs, cfg) or stop "start_worker"

  first = done_mb.receive(5.seconds) or stop "first completed"
  second = done_mb.receive(5.seconds) or stop "second completed"
  assert [first, second].sort == [crash_id, ok_id].sort
  stop_worker(sup)
  done_mb.close

  recs = list_recent(db, 10) or stop "list_recent"
  assert recs.all?(fn(r) r.state == "completed" end)
end
