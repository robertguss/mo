module JobPool
expose JobPool, start, enqueue, drain, shutdown
use Process
use Supervisor

enum JobQueueInternal(Job)
  DispatchJob(job: Job, reply: Pid(Bool))
  PullJobInternal(worker: ProcessId, reply: Pid(Option(Job)))
  JobDoneInternal(worker: ProcessId)
  WaitIdleInternal(reply: Pid(Unit))
  WatchAdmissionInternal(admission: ProcessId)
  DrainAndStopInternal
  StopQueueInternal(reply: Pid(Unit))
end

enum JobAdmissionMsg(Job)
  SubmitJob(job: Job)
  DrainJobs(reply: Pid(Unit))
  StopAdmission
end

struct JobPool(Job)
  queue: Pid(JobQueueInternal(Job))
  admission: Pid(JobAdmissionMsg(Job))
  supervisor: Pid(Supervisor.Msg)
end

struct JobWorkerCtx(Job, C)
  queue: Pid(JobQueueInternal(Job))
  app: C
  handler: fn(C, Job) : Unit
end

max_job_pool_pending = 4096

fn ignore_res[T, E](res: Result(T, E)) : Unit
  case res
    Ok(_): Unit
    Error(_): Unit
  end
end

fn wake_idle_waiters(
  processes: Processes,
  has_pending?: Bool,
  active_len: Int,
  waiters: List(Pid(Unit))
) : List(Pid(Unit))
  live_waiters = waiters.filter(fn(w) processes.alive?(w.id) end)
  return live_waiters if has_pending? or active_len > 0
  for w in live_waiters
    ignore_res(w.send(Unit))
  end
  []
end

fn drop_idle_worker[Job](
  processes: Processes,
  idle_workers: List((ProcessId, Pid(Option(Job)), MonitorRef)),
  wid: ProcessId
) : List((ProcessId, Pid(Option(Job)), MonitorRef))
  var kept: List((ProcessId, Pid(Option(Job)), MonitorRef)) = []
  for w in idle_workers
    if w.0 == wid
      processes.demonitor(w.2)
    else
      kept = kept.append(w)
    end
  end
  kept
end

fn finish_job_queue_shutdown[Job](
  processes: Processes,
  admission_mon: Option(MonitorRef),
  idle_workers: List((ProcessId, Pid(Option(Job)), MonitorRef)),
  active: List((ProcessId, MonitorRef)),
  drain_waiters: List(Pid(Unit))
) : Unit
  case admission_mon
    Some(mon): processes.demonitor(mon)
    None: Unit
  end
  for w in idle_workers
    processes.demonitor(w.2)
    ignore_res(w.1.send(None))
  end
  for a in active
    processes.demonitor(a.1)
  end
  for dw in drain_waiters
    ignore_res(dw.send(Unit))
  end
end

fn job_queue_loop[Job](processes: Processes, inbox: Mailbox(JobQueueInternal(Job))) : Unit
  var waiting_dispatch: Option((Job, Pid(Bool))) = None
  var idle_workers: List((ProcessId, Pid(Option(Job)), MonitorRef)) = []
  var active: List((ProcessId, MonitorRef)) = []
  var drain_waiters: List(Pid(Unit)) = []
  var admission_mon: Option(MonitorRef) = None
  var draining = false
  var admission_done = false
  var running = true
  while running
    case inbox.receive_signal(60.seconds)
      Error(Process.TimedOut): drain_waiters = drain_waiters.filter(
        fn(w) processes.alive?(w.id) end
      )
      Error(Process.Closed): running = false
      Ok(Process.Exit(from: _, reason: _)): Unit
      Ok(Process.CodeSwap):
        if Process.code_upgraded?(processes)
          draining = true
        end
      Ok(Process.Down(monitor: mon, reason: _)):
        if admission_mon == Some(mon)
          admission_mon = None
          admission_done = true
        else
          idle_workers = idle_workers.filter(fn(w) w.2 != mon end)
          active = active.filter(fn(a) a.1 != mon end)
          drain_waiters = wake_idle_waiters(
            processes,
            waiting_dispatch is Some(_),
            active.size,
            drain_waiters
          )
        end
      Ok(Process.Message(cmd)):
        case cmd
          DispatchJob(job: job, reply: disp_reply):
            var dispatched = false
            while not dispatched and not idle_workers.empty?
              w = idle_workers.first or break
              idle_workers = idle_workers.drop(1)
              case w.1.send(Some(job))
                Ok(_):
                  dispatched = true
                  active = active.append((w.0, w.2))
                Error(_): processes.demonitor(w.2)
              end
            end
            if dispatched
              ignore_res(disp_reply.send(true))
            else
              waiting_dispatch = Some((job, disp_reply))
            end
          PullJobInternal(worker: wid, reply: reply):
            idle_workers = drop_idle_worker(processes, idle_workers, wid)
            case waiting_dispatch
              Some((job, disp_reply)):
                case reply.send(Some(job))
                  Ok(_):
                    waiting_dispatch = None
                    case processes.monitor(inbox, wid)
                      Ok(mon): active = active.append((wid, mon))
                      Error(_): Unit
                    end
                    ignore_res(disp_reply.send(true))
                  Error(_): Unit
                end
              None:
                if draining and admission_done
                  ignore_res(reply.send(None))
                else
                  case processes.monitor(inbox, wid)
                    Ok(mon): idle_workers = idle_workers.append((wid, reply, mon))
                    Error(_): ignore_res(reply.send(None))
                  end
                end
            end
          JobDoneInternal(worker: wid):
            var kept: List((ProcessId, MonitorRef)) = []
            for a in active
              if a.0 == wid
                processes.demonitor(a.1)
              else
                kept = kept.append(a)
              end
            end
            active = kept
            drain_waiters = wake_idle_waiters(
              processes,
              waiting_dispatch is Some(_),
              active.size,
              drain_waiters
            )
          WaitIdleInternal(reply: reply):
            if waiting_dispatch is None and active.empty?
              ignore_res(reply.send(Unit))
            else
              drain_waiters = drain_waiters.filter(fn(w) processes.alive?(w.id) end).append(reply)
            end
          WatchAdmissionInternal(admission: aid):
            case admission_mon
              Some(old_mon): processes.demonitor(old_mon)
              None: Unit
            end
            admission_mon = None
            if processes.alive?(aid)
              case processes.monitor(inbox, aid)
                Ok(mon): admission_mon = Some(mon)
                Error(_): admission_done = true
              end
            else
              admission_done = true
            end
          DrainAndStopInternal:
            draining = true
            admission_done = true
          StopQueueInternal(reply: reply):
            case waiting_dispatch
              Some((_, disp_reply)): ignore_res(disp_reply.send(false))
              None: Unit
            end
            waiting_dispatch = None
            finish_job_queue_shutdown(processes, admission_mon, idle_workers, active, drain_waiters)
            admission_mon = None
            idle_workers = []
            active = []
            drain_waiters = []
            running = false
            ignore_res(reply.send(Unit))
        end
    end
    if draining and running and admission_done and waiting_dispatch is None and active.empty?
      finish_job_queue_shutdown(processes, admission_mon, idle_workers, active, drain_waiters)
      admission_mon = None
      idle_workers = []
      active = []
      drain_waiters = []
      running = false
    end
  end
  inbox.close
end

fn job_admission_loop[Job](
  processes: Processes,
  queue: Pid(JobQueueInternal(Job)),
  inbox: Mailbox(JobAdmissionMsg(Job))
) : Unit
  (ack_pid, ack_box) = case Processes.open_mailbox[Bool](processes, 1)
    Ok(pair): pair
    Error(_):
      inbox.close
      return Unit
  end
  var draining = false
  var running = true
  while running
    wait_dur = if draining: 100.milliseconds else: 200.milliseconds
    case inbox.receive_signal(wait_dur)
      Error(Process.TimedOut):
        if draining
          ignore_res(queue.send(DrainAndStopInternal))
          running = false
        else if not processes.alive?(queue.id)
          running = false
        end
      Error(Process.Closed): running = false
      Ok(Process.Exit(from: _, reason: _)): Unit
      Ok(Process.Down(monitor: _, reason: _)): Unit
      Ok(Process.CodeSwap):
        ignore_res(ack_box.receive_signal(0.milliseconds))
        if Process.code_upgraded?(processes)
          draining = true
        end
      Ok(Process.Message(cmd)):
        case cmd
          StopAdmission: running = false
          DrainJobs(reply: reply):
            case queue.send(WaitIdleInternal(reply: reply))
              Ok(_): Unit
              Error(_):
                ignore_res(reply.send(Unit))
                running = false
            end
          SubmitJob(job: job):
            case queue.send(DispatchJob(job: job, reply: ack_pid))
              Ok(_):
                var waiting = true
                while waiting
                  case ack_box.receive_signal(500.milliseconds)
                    Ok(Process.Message(true)): waiting = false
                    Ok(Process.Message(false)):
                      waiting = false
                      running = false
                    Ok(Process.CodeSwap):
                      if Process.code_upgraded?(processes)
                        draining = true
                      end
                    Ok(Process.Exit(from: _, reason: _)) | Ok(Process.Down(monitor: _, reason: _)): Unit
                    Error(Process.TimedOut):
                      if not processes.alive?(queue.id)
                        waiting = false
                        running = false
                      end
                    Error(Process.Closed):
                      waiting = false
                      running = false
                  end
                end
              Error(_): running = false
            end
        end
    end
  end
  ack_box.close
  inbox.close
end

fn job_worker_loop[Job, C](processes: Processes, wctx: JobWorkerCtx(Job, C), inbox: Mailbox(Unit)) : Unit
  inbox.close
  self_id = processes.self_id
  (pull_pid, pull_box) = case Processes.open_mailbox[Option(Job)](processes, 1)
    Ok(pair): pair
    Error(_): return Unit
  end
  ignore_res(pull_box.trap_exits(true))
  queue_mon = case processes.monitor(pull_box, wctx.queue.id)
    Ok(m): m
    Error(_):
      pull_box.close
      return Unit
  end
  var running = true
  while running
    case wctx.queue.send(PullJobInternal(worker: self_id, reply: pull_pid))
      Error(_): running = false
      Ok(_):
        var waiting = true
        while waiting and running
          case pull_box.receive_signal(5.seconds)
            Ok(Process.Message(Some(job))):
              waiting = false
              wctx.handler(wctx.app, job)
              ignore_res(wctx.queue.send(JobDoneInternal(worker: self_id)))
            Ok(Process.Message(None)):
              waiting = false
              running = false
            Ok(Process.Down(monitor: _, reason: _)):
              waiting = false
              running = false
            Ok(Process.Exit(from: _, reason: _)):
              if not Process.code_upgraded?(processes)
                waiting = false
                running = false
              end
            Ok(Process.CodeSwap): Unit
            Error(Process.TimedOut):
              if not processes.alive?(wctx.queue.id)
                waiting = false
                running = false
              end
            Error(Process.Closed):
              waiting = false
              running = false
          end
        end
    end
  end
  processes.demonitor(queue_mon)
  pull_box.close
end

fn start[Job, C](processes: Processes, app: C, concurrency: Int, handler: fn(C, Job) : Unit) : Result(
  JobPool(Job),
  Process.SpawnError
)
  return Error(Process.InvalidOptions) if concurrency < 1 or concurrency > 64
  queue_pid = try Process.spawn[JobQueueInternal(Job)](
    processes,
    fn(inbox)
      job_queue_loop(processes, inbox)
    end
  )
  admission_opts = Process.SpawnOptions(
    mailbox_capacity: max_job_pool_pending,
    max_heap_bytes: 1073741824
  )
  admission_pid = case processes.spawn[JobAdmissionMsg(Job)](
    admission_opts,
    fn(inbox)
      job_admission_loop(processes, queue_pid, inbox)
    end
  )
    Ok(pid): pid
    Error(err):
      ignore_res(
        Process.ask[JobQueueInternal(Job), Unit](
          processes,
          queue_pid,
          2.seconds,
          fn(reply) StopQueueInternal(reply: reply) end
        )
      )
      return Error(err)
  end
  ignore_res(queue_pid.send(WatchAdmissionInternal(admission: admission_pid.id)))
  wctx = JobWorkerCtx(queue: queue_pid, app: app, handler: handler)
  var children: List(Supervisor.ChildSpec(JobWorkerCtx(Job, C))) = []
  var idx = 0
  while idx < concurrency
    worker_name = "job-worker-#{idx}"
    children = children.append(
      Supervisor.child[JobWorkerCtx(Job, C)](
        worker_name,
        Supervisor.Transient,
        2.seconds,
        fn(procs, ctx)
          pid = try Process.spawn[Unit](
            procs,
            fn(mb)
              job_worker_loop(procs, ctx, mb)
            end
          )
          Ok(pid.id)
        end
      )
    )
    idx += 1
  end
  sup_spec = Supervisor.spec[JobWorkerCtx(Job, C)](Supervisor.OneForOne, 16, 10.seconds, children)
  case Supervisor.start[JobWorkerCtx(Job, C)](processes, wctx, sup_spec)
    Ok(sup_pid): Ok(JobPool(queue: queue_pid, admission: admission_pid, supervisor: sup_pid))
    Error(err):
      ignore_res(admission_pid.send(StopAdmission))
      ignore_res(
        Process.ask[JobQueueInternal(Job), Unit](
          processes,
          queue_pid,
          2.seconds,
          fn(reply) StopQueueInternal(reply: reply) end
        )
      )
      Error(err)
  end
end

fn enqueue[Job](pool: JobPool(Job), job: Job) : Result(Unit, Process.SendError)
  pool.admission.send(SubmitJob(job: job))
end

fn drain[Job](processes: Processes, pool: JobPool(Job), timeout: Duration) : Bool
  case Processes.open_mailbox[Unit](processes, 1)
    Ok((reply_pid, reply_box)):
      sent = case pool.admission.send_wait(DrainJobs(reply: reply_pid), timeout)
        Ok(_): true
        Error(_): false
      end
      done = if sent
        case reply_box.receive(timeout)
          Ok(Unit): true
          Error(_): false
        end
      else
        false
      end
      reply_box.close
      done
    Error(_): false
  end
end

fn shutdown[Job](processes: Processes, pool: JobPool(Job)) : Bool
  ignore_res(pool.supervisor.send(Supervisor.Shutdown))
  ignore_res(pool.admission.send(StopAdmission))
  case Process.ask[JobQueueInternal(Job), Unit](
    processes,
    pool.queue,
    5.seconds,
    fn(reply) StopQueueInternal(reply: reply) end
  )
    Ok(_): true
    Error(_): false
  end
end

test "JobPool recovers crashed workers under sim"
  procs = Processes.simulated(42)
  (done_pid, done_mb) = Processes.open_mailbox[Int](procs, 16) or stop "done"
  pool = start[Int, Pid(Int)](
    procs,
    done_pid,
    2,
    fn(sink, n)
      if n == 2
        stop "simulated worker crash"
      end
      ignore_res(sink.send(n * 10))
    end
  ) or
    stop "pool"
  assert enqueue(pool, 1) == Ok(Unit)
  assert enqueue(pool, 2) == Ok(Unit)
  assert enqueue(pool, 3) == Ok(Unit)
  assert enqueue(pool, 4) == Ok(Unit)
  assert drain(procs, pool, 5.seconds)

  var results: List(Int) = []
  var r = 0
  while r < 3
    val = done_mb.receive(1.second) or stop "missing job output"
    results = results.append(val)
    r += 1
  end
  assert results.sort == [10, 30, 40]
  done_mb.close
  assert shutdown(procs, pool)
  assert not shutdown(procs, pool)

  big_pool = start[Int, Unit](procs, Unit, 24, fn(_u, _n) Unit end) or stop "big_pool"
  assert shutdown(procs, big_pool)
end

test "JobPool.enqueue returns Full instead of dropping accepted jobs"
  procs = Processes.simulated(7)
  (gate_pid, gate_box) = Processes.open_mailbox[Unit](procs, 1) or stop "gate"
  (started_pid, started_box) = Processes.open_mailbox[Unit](procs, 1) or stop "started"
  (done_pid, done_box) = Processes.open_mailbox[Int](procs, 8) or stop "done"
  pool = start[Int, (Pid(Unit), Pid(Int), Pid(Unit))](
    procs,
    (started_pid, done_pid, gate_pid),
    1,
    fn(ctx, n)
      if n == 0
        ignore_res(ctx.0.send(Unit))
        ignore_res(ctx.2.send_wait(Unit, 5.seconds))
        ignore_res(ctx.2.send_wait(Unit, 5.seconds))
      end
      if n >= 4095
        ignore_res(ctx.1.send(n))
      end
    end
  ) or
    stop "job_pool_start"

  assert enqueue(pool, 0) == Ok(Unit)
  assert started_box.receive(2.seconds) == Ok(Unit)
  var accepted = 1
  var full_seen = 0
  for i in 1..4200
    case enqueue(pool, i)
      Ok(_): accepted += 1
      Error(Process.Full): full_seen += 1
      Error(_): stop "unexpected send error"
    end
  end
  assert full_seen > 0
  assert accepted <= max_job_pool_pending + 2

  assert gate_box.receive(2.seconds) == Ok(Unit)
  assert gate_box.receive(2.seconds) == Ok(Unit)
  assert drain(procs, pool, 30.seconds)
  var tail_done = 0
  while true
    case done_box.receive(50.milliseconds)
      Ok(_): tail_done += 1
      Error(_): break
    end
  end
  assert tail_done == accepted - 4095
  assert shutdown(procs, pool)
  gate_box.close
  started_box.close
  done_box.close
end
