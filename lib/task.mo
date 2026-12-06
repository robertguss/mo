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

fn cancel_active(processes: Processes, active: Map(MonitorRef, (Int, ProcessId))) : Unit
  for (mon, (_, id)) in active
    processes.demonitor(mon)
    ignore_result(processes.stop_process(id, 0.seconds))
  end
end

fn cancel_monitors(processes: Processes, active: Map(MonitorRef, ProcessId)) : Unit
  for (mon, id) in active
    processes.demonitor(mon)
    ignore_result(processes.stop_process(id, 0.seconds))
  end
end

fn all[T](processes: Processes, tasks: List(fn() : T)) : List(T)
  total = tasks.size
  if total == 0
    return []
  end
  window = if total < 64: total else: 64
  (reply, inbox) = case Processes.open_mailbox[(Int, T)](processes, window)
    Ok(pair): pair
    Error(err): stop spawn_detail(err)
  end
  var active: Map(MonitorRef, (Int, ProcessId)) = {}
  var results: Map(Int, T) = {}
  var next_index = 0
  var in_flight = 0
  while next_index < total or in_flight > 0
    while next_index < total and in_flight < window
      idx = next_index
      work = tasks.get(idx) or stop "Task.all index out of bounds"
      case Process.spawn[Unit](
        processes,
        fn(child_inbox)
          _ = child_inbox
          value = work()
          ignore_result(reply.send((idx, value)))
        end
      )
        Ok(pid):
          case processes.monitor(inbox, pid.id)
            Ok(mon):
              active = active.set(mon, (idx, pid.id))
              in_flight += 1
              next_index += 1
            Error(_):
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
      Ok(Process.Message((idx, value))): results = results.set(idx, value)
      Ok(Process.Down(monitor: mon, reason: reason)):
        case active.get(mon)
          None: Unit
          Some((idx, _)):
            active = active.remove(mon)
            in_flight -= 1
            if not results.has?(idx)
              cancel_active(processes, active)
              inbox.close
              stop exit_detail(reason)
            end
        end
      Ok(Process.Exit(from: _, reason: _)): Unit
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
  (reply, inbox) = case Processes.open_mailbox[BothMsg(A, B)](processes, 2)
    Ok(pair): pair
    Error(err): stop spawn_detail(err)
  end
  pid_l = case Process.spawn[Unit](
    processes,
    fn(child_inbox)
      _ = child_inbox
      value = left()
      ignore_result(reply.send(Left(value)))
    end
  )
    Ok(pid): pid
    Error(err):
      inbox.close
      stop spawn_detail(err)
  end
  mon_l = case processes.monitor(inbox, pid_l.id)
    Ok(mon): mon
    Error(_):
      ignore_result(processes.stop_process(pid_l.id, 0.seconds))
      inbox.close
      stop "Task.both could not monitor left worker"
  end
  pid_r = case Process.spawn[Unit](
    processes,
    fn(child_inbox)
      _ = child_inbox
      value = right()
      ignore_result(reply.send(Right(value)))
    end
  )
    Ok(pid): pid
    Error(err):
      processes.demonitor(mon_l)
      ignore_result(processes.stop_process(pid_l.id, 0.seconds))
      inbox.close
      stop spawn_detail(err)
  end
  mon_r = case processes.monitor(inbox, pid_r.id)
    Ok(mon): mon
    Error(_):
      processes.demonitor(mon_l)
      ignore_result(processes.stop_process(pid_l.id, 0.seconds))
      ignore_result(processes.stop_process(pid_r.id, 0.seconds))
      inbox.close
      stop "Task.both could not monitor right worker"
  end
  var left_val: Option(A) = None
  var right_val: Option(B) = None
  var left_done = false
  var right_done = false
  while not left_done or not right_done
    case inbox.receive_signal(60.seconds)
      Ok(Process.Message(Left(value))): left_val = Some(value)
      Ok(Process.Message(Right(value))): right_val = Some(value)
      Ok(Process.Down(monitor: mon, reason: reason)):
        if mon == mon_l
          left_done = true
          if left_val is None
            processes.demonitor(mon_r)
            ignore_result(processes.stop_process(pid_r.id, 0.seconds))
            inbox.close
            stop exit_detail(reason)
          end
        else if mon == mon_r
          right_done = true
          if right_val is None
            processes.demonitor(mon_l)
            ignore_result(processes.stop_process(pid_l.id, 0.seconds))
            inbox.close
            stop exit_detail(reason)
          end
        end
      Ok(Process.Exit(from: _, reason: _)): Unit
      Error(Process.TimedOut): Unit
      Error(Process.Closed):
        processes.demonitor(mon_l)
        processes.demonitor(mon_r)
        ignore_result(processes.stop_process(pid_l.id, 0.seconds))
        ignore_result(processes.stop_process(pid_r.id, 0.seconds))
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
  cap = if total < 4096: total else: 4096
  (reply, inbox) = case Processes.open_mailbox[T](processes, cap)
    Ok(pair): pair
    Error(err): stop spawn_detail(err)
  end
  var active: Map(MonitorRef, ProcessId) = {}
  for work in tasks
    case Process.spawn[Unit](
      processes,
      fn(child_inbox)
        _ = child_inbox
        value = work()
        ignore_result(reply.send(value))
      end
    )
      Ok(pid):
        case processes.monitor(inbox, pid.id)
          Ok(mon): active = active.set(mon, pid.id)
          Error(_):
            ignore_result(processes.stop_process(pid.id, 0.seconds))
            cancel_monitors(processes, active)
            inbox.close
            stop "Task.race could not monitor worker"
        end
      Error(err):
        cancel_monitors(processes, active)
        inbox.close
        stop spawn_detail(err)
    end
  end
  var winner: Option(T) = None
  while winner is None
    case inbox.receive_signal(60.seconds)
      Ok(Process.Message(value)): winner = Some(value)
      Ok(Process.Down(monitor: mon, reason: reason)):
        if active.has?(mon)
          active = active.remove(mon)
          cancel_monitors(processes, active)
          inbox.close
          stop exit_detail(reason)
        end
      Ok(Process.Exit(from: _, reason: _)): Unit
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
  (reply, inbox) = case Processes.open_mailbox[(Int, U)](processes, window)
    Ok(pair): pair
    Error(err): stop spawn_detail(err)
  end
  var active: Map(MonitorRef, (Int, ProcessId)) = {}
  var results: Map(Int, U) = {}
  var next_index = 0
  var in_flight = 0
  while next_index < total or in_flight > 0
    while next_index < total and in_flight < window
      idx = next_index
      item = items.get(idx) or stop "Task.map_bounded index out of bounds"
      case Process.spawn[Unit](
        processes,
        fn(child_inbox)
          _ = child_inbox
          value = work(item)
          ignore_result(reply.send((idx, value)))
        end
      )
        Ok(pid):
          case processes.monitor(inbox, pid.id)
            Ok(mon):
              active = active.set(mon, (idx, pid.id))
              in_flight += 1
              next_index += 1
            Error(_):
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
      Ok(Process.Message((idx, value))): results = results.set(idx, value)
      Ok(Process.Down(monitor: mon, reason: reason)):
        case active.get(mon)
          None: Unit
          Some((idx, _)):
            active = active.remove(mon)
            in_flight -= 1
            if not results.has?(idx)
              cancel_active(processes, active)
              inbox.close
              stop exit_detail(reason)
            end
        end
      Ok(Process.Exit(from: _, reason: _)): Unit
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

test "structured tasks preserve result order under simulated processes"
  processes = Processes.simulated(7)
  assert all(processes, [fn() 4 end, fn() 9 end]) == [4, 9]
  assert all[Int](processes, []) == []
  assert both(processes, fn() 5 end, fn() "other" end) == (5, "other")
  selected = race(processes, [fn() 3 end, fn() 7 end])
  assert selected == Some(3) or selected == Some(7)
  assert race[Int](processes, []) == None
  assert map_bounded(processes, [1, 2, 3], 2, fn(n) n * 2 end) == [2, 4, 6]
  assert map_bounded[Int, Int](processes, [], 2, fn(n) n end) == []
  narrow = processes.max_children(2) or stop "narrow"
  assert all(narrow, [fn() 1 end, fn() 2 end, fn() 3 end, fn() 4 end]) == [1, 2, 3, 4]
end
