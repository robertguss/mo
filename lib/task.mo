module Task
expose all, both, race, map_bounded
use Process

enum BothMsg(A, B)
  Left(A)
  Right(B)
end

fn exit_detail(reason: Process.ExitReason) : Text
  case reason
    Process.Normal: "task exited without producing a result"
    Process.Stopped(reason: msg): msg
    Process.OutOfMemory: "running out of memory (--max-heap)"
    Process.WorkLimit: "task exceeded work limit"
    Process.Killed: "task was killed"
    Process.SimulatedCrash: "task crashed in simulation"
    Process.CodePurged: "task purged during code upgrade"
  end
end

fn spawn_detail(err: Process.SpawnError) : Text
  case err
    Process.TooManyChildren: "Task could not spawn worker: too many children"
    Process.TooManyMailboxes: "Task could not spawn worker: too many mailboxes"
    Process.InvalidOptions: "Task could not spawn worker: invalid options"
    Process.Shutdown: "Task could not spawn worker: scheduler shutting down"
  end
end

fn ignore_result[T, E](result: Result(T, E)) : Unit
  case result
    Ok(_): Unit
    Error(_): Unit
  end
end

fn send_task_result[M](reply: Pid(M), msg: M) : Unit
  case reply.send_wait(msg, 36500.days)
    Ok(Unit): Unit
    Error(Process.Dead): Unit
    Error(Process.TooLarge): stop "task result exceeded maximum message size"
    Error(Process.Full): stop "task result delivery timed out"
  end
end

fn cancel_active(processes: Processes, active: Map(MonitorRef, (Int, ProcessId))) : Unit
  for (mon, (_, id)) in active
    processes.demonitor(mon)
    processes.unlink(id)
    ignore_result(processes.stop_process(id, 0.seconds))
  end
end

fn cancel_monitors(processes: Processes, active: Map(MonitorRef, ProcessId)) : Unit
  for (mon, id) in active
    processes.demonitor(mon)
    processes.unlink(id)
    ignore_result(processes.stop_process(id, 0.seconds))
  end
end

fn all[T](processes: Processes, tasks: List(fn() : T)) : List(T)
  total = tasks.size
  if total == 0
    return []
  end
  window = if total < 64: total else: 64
  cap = if window < 16: 16 else: window
  (reply, inbox) = case Processes.open_mailbox[(Int, T)](processes, cap)
    Ok(pair): pair
    Error(err): stop spawn_detail(err)
  end
  ignore_result(inbox.trap_exits(true))
  var active: Map(MonitorRef, (Int, ProcessId)) = {}
  var spawned_pids: Set(ProcessId) = Set.empty
  var results: Map(Int, T) = {}
  var next_index = 0
  var in_flight = 0
  while next_index < total or in_flight > 0
    while next_index < total and in_flight < window
      idx = next_index
      work = tasks.get(idx) or stop "Task.all index out of bounds"
      case Process.spawn_linked[Unit](
        processes,
        fn(child_inbox)
          _ = child_inbox
          value = work()
          send_task_result(reply, (idx, value))
        end
      )
        Ok(pid):
          spawned_pids = spawned_pids.add(pid.id)
          case processes.monitor(inbox, pid.id)
            Ok(mon):
              active = active.set(mon, (idx, pid.id))
              in_flight += 1
              next_index += 1
            Error(_):
              processes.unlink(pid.id)
              ignore_result(processes.stop_process(pid.id, 0.seconds))
              cancel_active(processes, active)
              inbox.close
              stop "Task.all could not monitor worker"
          end
        Error(Process.TooManyChildren):
          if in_flight > 0
            break
          end
          cancel_active(processes, active)
          inbox.close
          stop spawn_detail(Process.TooManyChildren)
        Error(err):
          cancel_active(processes, active)
          inbox.close
          stop spawn_detail(err)
      end
    end
    case inbox.receive_signal(60.seconds)
      Ok(Process.Message((idx, value))):
        if not results.has?(idx)
          results = results.set(idx, value)
        end
      Ok(Process.Down(monitor: mon, reason: reason)):
        case active.get(mon)
          None: Unit
          Some((idx, id)):
            processes.unlink(id)
            active = active.remove(mon)
            in_flight -= 1
            if not results.has?(idx)
              cancel_active(processes, active)
              inbox.close
              stop exit_detail(reason)
            end
        end
      Ok(Process.Exit(from: from, reason: reason)):
        if not spawned_pids.has?(from) and not (reason is Process.Normal)
          cancel_active(processes, active)
          inbox.close
          stop exit_detail(reason)
        end
      Ok(Process.CodeSwap): Unit
      Error(Process.TimedOut): Unit
      Error(Process.Closed):
        cancel_active(processes, active)
        stop "Task.all reply mailbox closed"
    end
  end
  inbox.close
  var ordered: List(T) = []
  for i in 0..total
    item = results.get(i) or stop "Task.all missing worker result"
    ordered = ordered.append(item)
  end
  ordered
end

fn both[A, B](processes: Processes, left: fn() : A, right: fn() : B) : (A, B)
  (reply, inbox) = case Processes.open_mailbox[BothMsg(A, B)](processes, 8)
    Ok(pair): pair
    Error(err): stop spawn_detail(err)
  end
  ignore_result(inbox.trap_exits(true))
  var spawned_pids: Set(ProcessId) = Set.empty
  pid_l = case Process.spawn_linked[Unit](
    processes,
    fn(child_inbox)
      _ = child_inbox
      value = left()
      send_task_result(reply, Left(value))
    end
  )
    Ok(pid): pid
    Error(err):
      inbox.close
      stop spawn_detail(err)
  end
  spawned_pids = spawned_pids.add(pid_l.id)
  mon_l = case processes.monitor(inbox, pid_l.id)
    Ok(mon): mon
    Error(_):
      processes.unlink(pid_l.id)
      ignore_result(processes.stop_process(pid_l.id, 0.seconds))
      inbox.close
      stop "Task.both could not monitor left worker"
  end

  var has_left = false
  var has_right = false
  var left_val: Option(A) = None
  var right_val: Option(B) = None
  var left_done = false
  var right_done = false
  var right_started = false
  var pid_r_id = pid_l.id
  var mon_r = mon_l

  while not left_done or not right_done or not right_started
    if not right_started
      case Process.spawn_linked[Unit](
        processes,
        fn(child_inbox)
          _ = child_inbox
          value = right()
          send_task_result(reply, Right(value))
        end
      )
        Ok(pid_r):
          spawned_pids = spawned_pids.add(pid_r.id)
          pid_r_id = pid_r.id
          case processes.monitor(inbox, pid_r.id)
            Ok(mon):
              mon_r = mon
              right_started = true
            Error(_):
              processes.demonitor(mon_l)
              processes.unlink(pid_l.id)
              processes.unlink(pid_r.id)
              ignore_result(processes.stop_process(pid_l.id, 0.seconds))
              ignore_result(processes.stop_process(pid_r.id, 0.seconds))
              inbox.close
              stop "Task.both could not monitor right worker"
          end
        Error(Process.TooManyChildren):
          if left_done
            inbox.close
            stop spawn_detail(Process.TooManyChildren)
          end
        Error(err):
          processes.demonitor(mon_l)
          processes.unlink(pid_l.id)
          ignore_result(processes.stop_process(pid_l.id, 0.seconds))
          inbox.close
          stop spawn_detail(err)
      end
    end
    if left_done and right_started and right_done
      break
    end
    case inbox.receive_signal(60.seconds)
      Ok(Process.Message(Left(value))):
        if not has_left
          left_val = Some(value)
          has_left = true
        end
      Ok(Process.Message(Right(value))):
        if not has_right
          right_val = Some(value)
          has_right = true
        end
      Ok(Process.Down(monitor: mon, reason: reason)):
        if mon == mon_l
          processes.unlink(pid_l.id)
          left_done = true
          if not has_left
            if right_started and not right_done
              processes.demonitor(mon_r)
              processes.unlink(pid_r_id)
              ignore_result(processes.stop_process(pid_r_id, 0.seconds))
            end
            inbox.close
            stop exit_detail(reason)
          end
        else if right_started and mon == mon_r
          processes.unlink(pid_r_id)
          right_done = true
          if not has_right
            if not left_done
              processes.demonitor(mon_l)
              processes.unlink(pid_l.id)
              ignore_result(processes.stop_process(pid_l.id, 0.seconds))
            end
            inbox.close
            stop exit_detail(reason)
          end
        end
      Ok(Process.Exit(from: from, reason: reason)):
        if not spawned_pids.has?(from) and not (reason is Process.Normal)
          if not left_done
            processes.demonitor(mon_l)
            processes.unlink(pid_l.id)
            ignore_result(processes.stop_process(pid_l.id, 0.seconds))
          end
          if right_started and not right_done
            processes.demonitor(mon_r)
            processes.unlink(pid_r_id)
            ignore_result(processes.stop_process(pid_r_id, 0.seconds))
          end
          inbox.close
          stop exit_detail(reason)
        end
      Ok(Process.CodeSwap): Unit
      Error(Process.TimedOut): Unit
      Error(Process.Closed):
        if not left_done
          processes.demonitor(mon_l)
          processes.unlink(pid_l.id)
          ignore_result(processes.stop_process(pid_l.id, 0.seconds))
        end
        if right_started and not right_done
          processes.demonitor(mon_r)
          processes.unlink(pid_r_id)
          ignore_result(processes.stop_process(pid_r_id, 0.seconds))
        end
        stop "Task.both reply mailbox closed"
    end
  end
  inbox.close
  a = left_val or stop "Task.both missing left result"
  b = right_val or stop "Task.both missing right result"
  (a, b)
end

fn race[T](processes: Processes, tasks: List(fn() : T)) : Option(T)
  total = tasks.size
  if total == 0
    return None
  end
  window = if total < 64: total else: 64
  cap = if window < 16: 16 else: window
  (reply, inbox) = case Processes.open_mailbox[T](processes, cap)
    Ok(pair): pair
    Error(err): stop spawn_detail(err)
  end
  ignore_result(inbox.trap_exits(true))
  var active: Map(MonitorRef, ProcessId) = {}
  var spawned_pids: Set(ProcessId) = Set.empty
  var next_index = 0
  var in_flight = 0
  var winner: Option(T) = None
  while winner is None and (next_index < total or in_flight > 0)
    while next_index < total and in_flight < window
      idx = next_index
      work = tasks.get(idx) or stop "Task.race index out of bounds"
      case Process.spawn_linked[Unit](
        processes,
        fn(child_inbox)
          _ = child_inbox
          value = work()
          send_task_result(reply, value)
        end
      )
        Ok(pid):
          spawned_pids = spawned_pids.add(pid.id)
          case processes.monitor(inbox, pid.id)
            Ok(mon):
              active = active.set(mon, pid.id)
              in_flight += 1
              next_index += 1
            Error(_):
              processes.unlink(pid.id)
              ignore_result(processes.stop_process(pid.id, 0.seconds))
              cancel_monitors(processes, active)
              inbox.close
              stop "Task.race could not monitor worker"
          end
        Error(Process.TooManyChildren):
          if in_flight > 0
            break
          end
          cancel_monitors(processes, active)
          inbox.close
          stop spawn_detail(Process.TooManyChildren)
        Error(err):
          cancel_monitors(processes, active)
          inbox.close
          stop spawn_detail(err)
      end
    end
    case inbox.receive_signal(60.seconds)
      Ok(Process.Message(value)): winner = Some(value)
      Ok(Process.Down(monitor: mon, reason: reason)):
        if active.get(mon) is Some(id)
          processes.unlink(id)
          active = active.remove(mon)
          in_flight -= 1
          case inbox.receive(0.seconds)
            Ok(value): winner = Some(value)
            Error(_):
              cancel_monitors(processes, active)
              inbox.close
              stop exit_detail(reason)
          end
        end
      Ok(Process.Exit(from: from, reason: reason)):
        if not spawned_pids.has?(from) and not (reason is Process.Normal)
          cancel_monitors(processes, active)
          inbox.close
          stop exit_detail(reason)
        end
      Ok(Process.CodeSwap): Unit
      Error(Process.TimedOut): Unit
      Error(Process.Closed):
        cancel_monitors(processes, active)
        stop "Task.race reply mailbox closed"
    end
  end
  cancel_monitors(processes, active)
  inbox.close
  winner
end

fn map_bounded[T, U](processes: Processes, items: List(T), max_concurrency: Int, work: fn(T) : U) : List(
  U
)
  if max_concurrency < 1 or max_concurrency > 64
    stop "Task.map_bounded requires concurrency from 1 to 64"
  end
  total = items.size
  if total == 0
    return []
  end
  window = if total < max_concurrency: total else: max_concurrency
  cap = if window < 16: 16 else: window
  (reply, inbox) = case Processes.open_mailbox[(Int, U)](processes, cap)
    Ok(pair): pair
    Error(err): stop spawn_detail(err)
  end
  ignore_result(inbox.trap_exits(true))
  var active: Map(MonitorRef, (Int, ProcessId)) = {}
  var spawned_pids: Set(ProcessId) = Set.empty
  var results: Map(Int, U) = {}
  var next_index = 0
  var in_flight = 0
  while next_index < total or in_flight > 0
    while next_index < total and in_flight < window
      idx = next_index
      item = items.get(idx) or stop "Task.map_bounded index out of bounds"
      case Process.spawn_linked[Unit](
        processes,
        fn(child_inbox)
          _ = child_inbox
          value = work(item)
          send_task_result(reply, (idx, value))
        end
      )
        Ok(pid):
          spawned_pids = spawned_pids.add(pid.id)
          case processes.monitor(inbox, pid.id)
            Ok(mon):
              active = active.set(mon, (idx, pid.id))
              in_flight += 1
              next_index += 1
            Error(_):
              processes.unlink(pid.id)
              ignore_result(processes.stop_process(pid.id, 0.seconds))
              cancel_active(processes, active)
              inbox.close
              stop "Task.map_bounded could not monitor worker"
          end
        Error(Process.TooManyChildren):
          if in_flight > 0
            break
          end
          cancel_active(processes, active)
          inbox.close
          stop spawn_detail(Process.TooManyChildren)
        Error(err):
          cancel_active(processes, active)
          inbox.close
          stop spawn_detail(err)
      end
    end
    case inbox.receive_signal(60.seconds)
      Ok(Process.Message((idx, value))):
        if not results.has?(idx)
          results = results.set(idx, value)
        end
      Ok(Process.Down(monitor: mon, reason: reason)):
        case active.get(mon)
          None: Unit
          Some((idx, id)):
            processes.unlink(id)
            active = active.remove(mon)
            in_flight -= 1
            if not results.has?(idx)
              cancel_active(processes, active)
              inbox.close
              stop exit_detail(reason)
            end
        end
      Ok(Process.Exit(from: from, reason: reason)):
        if not spawned_pids.has?(from) and not (reason is Process.Normal)
          cancel_active(processes, active)
          inbox.close
          stop exit_detail(reason)
        end
      Ok(Process.CodeSwap): Unit
      Error(Process.TimedOut): Unit
      Error(Process.Closed):
        cancel_active(processes, active)
        stop "Task.map_bounded reply mailbox closed"
    end
  end
  inbox.close
  var ordered: List(U) = []
  for i in 0..total
    item = results.get(i) or stop "Task.map_bounded missing worker result"
    ordered = ordered.append(item)
  end
  ordered
end

test "structured tasks preserve result order, handle tight quotas, and cancel nested tasks"
  processes = Processes.simulated(7)
  assert all(processes, [fn() 4 end, fn() 9 end, fn() 16 end]) == [4, 9, 16]
  assert all[Int](processes, []) == []
  assert both(processes, fn() 5 end, fn() "other" end) == (5, "other")
  selected = race(processes, [fn() 3 end, fn() 7 end])
  assert selected == Some(3) or selected == Some(7)
  assert race[Int](processes, []) == None
  assert map_bounded(processes, [1, 2, 3, 4], 2, fn(n) n * 2 end) == [2, 4, 6, 8]
  assert map_bounded[Int, Int](processes, [], 2, fn(n) n end) == []
  assert map_bounded(processes, [10], 1, fn(n) n + 1 end) == [11]
  assert map_bounded(processes, [10], 64, fn(n) n + 1 end) == [11]

  narrow_1 = processes.max_children(1) or stop "narrow_1"
  assert all(narrow_1, [fn() 1 end, fn() 2 end, fn() 3 end]) == [1, 2, 3]
  assert both(narrow_1, fn() 10 end, fn() 20 end) == (10, 20)
  raced_narrow = race(narrow_1, [fn() 99 end, fn() 100 end])
  assert raced_narrow == Some(99) or raced_narrow == Some(100)

  (leaf_pid, leaf_inbox) = Processes.open_mailbox[ProcessId](processes, 4) or stop "leaf"
  winner = race(
    processes,
    [
      fn()
        _ = all(
          processes,
          [
            fn()
              p = Process.spawn_linked[Int](
                processes,
                fn(inb)
                  ignore_result(inb.receive(60.seconds))
                end
              ) or
                stop "spawn leaf"
              ignore_result(leaf_pid.send(p.id))
              (_, wait_inb) = Processes.open_mailbox[Int](processes, 1) or stop "wait"
              ignore_result(wait_inb.receive(60.seconds))
              wait_inb.close
              0
            end
          ]
        )
        "slow"
      end,
      fn()
        (_, pause) = Processes.open_mailbox[Int](processes, 1) or stop "pause"
        ignore_result(pause.receive(20.milliseconds))
        pause.close
        "fast"
      end
    ]
  )
  assert winner == Some("fast")
  if leaf_inbox.receive(0.seconds) is Ok(grandchild_id)
    assert not processes.alive?(grandchild_id)
  end
  leaf_inbox.close
end
