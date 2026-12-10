module Worker
expose PoolConfig(..), start_pool, stop_pool
use Jobs
use Json
use Process
use Supervisor

struct PoolConfig(C)
  worker_count: Int
  config: Jobs.WorkerConfig(C)
end

fn ignore_res[T, E](res: Result(T, E)) : Unit
  case res
    Ok(_): Unit
    Error(_): Unit
  end
end

fn worker_loop[C](processes: Processes, cfg: Jobs.WorkerConfig(C), inbox: Mailbox(Unit)) : Unit
  ignore_res(inbox.trap_exits(true))
  db = case cfg.sql.open(cfg.db_path)
    Ok(d): d
    Error(_):
      ignore_res(inbox.receive_signal(cfg.poll_interval))
      inbox.close
      return Unit
  end
  ignore_res(Jobs.requeue_stale_running(db, cfg.clock, cfg.stale_after_seconds))
  var running = true
  var ticks = 0
  while running
    ticks += 1
    if ticks >= 16
      ticks = 0
      ignore_res(Jobs.requeue_stale_running(db, cfg.clock, cfg.stale_after_seconds))
    end
    var batch = 0
    while batch < 64
      case Jobs.drain_once(db, cfg.clock, cfg.context, cfg.handler)
        Ok(true): batch += 1
        Ok(false) | Error(_): break
      end
    end
    case inbox.receive_signal(cfg.poll_interval)
      Ok(Process.Message(Unit)) | Ok(Process.Exit(from: _, reason: _)) | Error(Process.Closed): running =
      false
      Ok(Process.CodeSwap):
        if Process.code_upgraded?(processes)
          running = false
        end
      Ok(Process.Down(monitor: _, reason: _)) | Error(Process.TimedOut): Unit
    end
  end
  inbox.close
end

fn start_pool[C](processes: Processes, pool: PoolConfig(C)) : Result(
  Pid(Supervisor.Msg),
  Process.SpawnError
)
  count = if pool.worker_count < 1: 1 else: pool.worker_count
  var specs: List(Supervisor.ChildSpec(Jobs.WorkerConfig(C))) = []
  for idx in 0..count
    name = "worker-pool-#{idx}"
    child = Supervisor.child[Jobs.WorkerConfig(C)](
      name,
      Supervisor.Permanent,
      2.seconds,
      fn(procs, worker_cfg)
        pid = try Process.spawn[Unit](
          procs,
          fn(mb)
            worker_loop(procs, worker_cfg, mb)
          end
        )
        Ok(pid.id)
      end
    )
    specs = specs.append(child)
  end
  sup = Supervisor.spec[Jobs.WorkerConfig(C)](Supervisor.OneForOne, 16, 10.seconds, specs)
  Supervisor.start[Jobs.WorkerConfig(C)](processes, pool.config, sup)
end

fn stop_pool(supervisor: Pid(Supervisor.Msg)) : Unit
  ignore_res(supervisor.send(Supervisor.Shutdown))
end

test "supervised multi-worker pool drains queued SQLite jobs and shuts down cleanly"
  sql = Sqlite.in_memory()
  assert sql.open("pool.db") is Ok(db)
  assert Jobs.init_schema(db) == Ok(Unit)
  rng = SecureRandom.seeded(7)
  t0 = Time.parse("2026-12-06T00:00:00Z") or stop "valid t0"
  clock = Clock.fixed(t0)
  for i in 0..6
    assert Jobs.enqueue(db, rng, clock, "email", Json.Object({"n": Json.int(i)})) is Ok(_)
  end
  procs = Processes.simulated(11)
  worker_cfg = Jobs.WorkerConfig(
    sql: sql,
    db_path: "pool.db",
    clock: clock,
    poll_interval: 5.milliseconds,
    stale_after_seconds: 60,
    context: Unit,
    handler: fn(_job, _ctx) Ok(Unit) end
  )
  assert start_pool(procs, PoolConfig(worker_count: 2, config: worker_cfg)) is Ok(sup)
  clock.sleep(30.milliseconds)
  stop_pool(sup)
  clock.sleep(10.milliseconds)
  assert Jobs.list_recent(db, 10) is Ok(rows)
  assert rows.size == 6
  assert rows.all?(fn(row) row.state == "completed" end)
end
