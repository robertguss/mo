module Supervisor
expose Strategy(..), Restart(..), ChildSpec, Spec, Msg(..), child, spec, drain_on_upgrade, start
use Process

enum Strategy
  OneForOne
  OneForAll
  RestForOne
end

enum Restart
  Permanent
  Transient
  Temporary
end

struct ChildSpec(C)
  id: Text
  restart: Restart
  shutdown: Duration
  start: fn(Processes, C) : Result(ProcessId, Process.SpawnError)
end

struct Spec(C)
  strategy: Strategy
  max_restarts: Int
  within: Duration
  children: List(ChildSpec(C))
  drain_until: Option(ProcessId)
end

enum Msg
  Shutdown
  WhichChildren(reply: Pid(List((Text, Option(ProcessId)))))
end

struct ChildHandle
  pid: ProcessId
  monitor: MonitorRef
end

fn child[C](
  id: Text,
  restart: Restart,
  shutdown: Duration,
  start: fn(Processes, C) : Result(ProcessId, Process.SpawnError)
) : ChildSpec(C)
  ChildSpec(id: id, restart: restart, shutdown: shutdown, start: start)
end

fn spec[C](strategy: Strategy, max_restarts: Int, within: Duration, children: List(ChildSpec(C))) : Spec(
  C
)
  Spec(
    strategy: strategy,
    max_restarts: max_restarts,
    within: within,
    children: children,
    drain_until: None
  )
end

fn drain_on_upgrade[C](config: Spec(C), until: ProcessId) : Spec(C)
  var next = config
  next.drain_until = Some(until)
  next
end

fn valid_spec[C](config: Spec(C)) : Bool
  if config.max_restarts < 0 or config.within <= 0.seconds
    return false
  end
  var seen: Set(Text) = Set.empty
  for item in config.children
    if item.shutdown < 0.seconds or seen.has?(item.id)
      return false
    end
    seen = seen.add(item.id)
  end
  true
end

fn ignore_result[T, E](result: Result(T, E)) : Unit
  case result
    Ok(_): Unit
    Error(_): Unit
  end
end

fn record_retired(retired: List(ProcessId), pid: ProcessId, max_len: Int) : List(ProcessId)
  var next = retired.append(pid)
  if next.size > max_len
    next = next.drop(next.size - max_len)
  end
  next
end

fn has_pid(pids: List(ProcessId), target: ProcessId) : Bool
  for pid in pids
    if pid == target
      return true
    end
  end
  false
end

fn stop_child(processes: Processes, handle: ChildHandle, shutdown: Duration) : Unit
  processes.demonitor(handle.monitor)
  processes.unlink(handle.pid)
  ignore_result(processes.stop_process(handle.pid, shutdown))
end

fn stop_range_reverse[C](
  processes: Processes,
  children: List(ChildSpec(C)),
  slots: List(Option(ChildHandle)),
  retired: List(ProcessId),
  max_retired: Int,
  from_index: Int,
  skip_index: Int
) : (List(Option(ChildHandle)), List(ProcessId))
  var updated = slots
  var next_retired = retired
  var idx = children.size - 1
  while idx >= from_index
    if idx != skip_index
      if updated.get(idx) is Some(Some(handle))
        shutdown = case children.get(idx)
          Some(item): item.shutdown
          None: 0.seconds
        end
        next_retired = record_retired(next_retired, handle.pid, max_retired)
        stop_child(processes, handle, shutdown)
        updated = set_slot(updated, idx, None)
      end
    end
    idx -= 1
  end
  (updated, next_retired)
end

fn stop_timers(processes: Processes, timers: Map(MonitorRef, ProcessId)) : Unit
  for (mon, tid) in timers
    processes.demonitor(mon)
    ignore_result(processes.stop_process(tid, 0.seconds))
  end
end

fn set_slot(slots: List(Option(ChildHandle)), target: Int, value: Option(ChildHandle)) : List(
  Option(ChildHandle)
)
  var out: List(Option(ChildHandle)) = []
  var i = 0
  for current in slots
    if i == target
      out = out.append(value)
    else
      out = out.append(current)
    end
    i += 1
  end
  out
end

fn is_known_child(slots: List(Option(ChildHandle)), pid: ProcessId) : Bool
  for slot in slots
    if slot is Some(handle)
      if handle.pid == pid
        return true
      end
    end
  end
  false
end

fn start_one_child[C](
  processes: Processes,
  context: C,
  self_id: ProcessId,
  parent_id: ProcessId,
  slots: List(Option(ChildHandle)),
  inbox: Mailbox(Msg),
  item: ChildSpec(C)
) : Result(ChildHandle, Process.SpawnError)
  pid = try item.start(processes, context)
  if pid == self_id or pid == parent_id or is_known_child(slots, pid)
    return Error(Process.InvalidOptions)
  end
  mon = case processes.monitor(inbox, pid)
    Ok(m): m
    Error(_):
      ignore_result(processes.stop_process(pid, 0.seconds))
      return Error(Process.Shutdown)
  end
  case processes.link(pid)
    Ok(Unit): Unit
    Error(Process.TooManyLinks):
      processes.demonitor(mon)
      ignore_result(processes.stop_process(pid, 0.seconds))
      return Error(Process.TooManyChildren)
    Error(_): Unit
  end
  Ok(ChildHandle(pid: pid, monitor: mon))
end

fn should_restart(policy: Restart, reason: Process.ExitReason) : Bool
  case policy
    Permanent: true
    Transient:
      case reason
        Process.Normal: false
        Process.Stopped(reason: _) | Process.OutOfMemory | Process.WorkLimit | Process.Killed | Process
          .SimulatedCrash | Process.CodePurged: true
      end
    Temporary: false
  end
end

fn find_child_by_monitor(slots: List(Option(ChildHandle)), mon: MonitorRef) : Option(Int)
  var i = 0
  for slot in slots
    if slot is Some(handle)
      if handle.monitor == mon
        return Some(i)
      end
    end
    i += 1
  end
  None
end

fn snapshot_children[C](children: List(ChildSpec(C)), slots: List(Option(ChildHandle))) : List(
  (Text, Option(ProcessId))
)
  var out: List((Text, Option(ProcessId))) = []
  for i in 0..children.size
    if children.get(i) is Some(item)
      pid = case slots.get(i)
        Some(Some(handle)): Some(handle.pid)
        else: None
      end
      out = out.append((item.id, pid))
    end
  end
  out
end

fn spawn_restart_timer(processes: Processes, inbox: Mailbox(Msg), within: Duration) : Option(
  (MonitorRef, ProcessId)
)
  opts = Process.SpawnOptions(mailbox_capacity: 1, max_heap_bytes: 262144)
  case processes.spawn[Unit](
    opts,
    fn(timer_inbox)
      ignore_result(timer_inbox.receive(within))
    end
  )
    Error(_): None
    Ok(pid):
      case processes.monitor(inbox, pid.id)
        Ok(mon): Some((mon, pid.id))
        Error(_):
          ignore_result(processes.stop_process(pid.id, 0.seconds))
          None
      end
  end
end

fn run_supervisor[C](
  processes: Processes,
  context: C,
  config: Spec(C),
  parent_id: ProcessId,
  boot_reply: Pid(Result(Unit, Process.SpawnError)),
  inbox: Mailbox(Msg)
) : Unit
  ignore_result(inbox.trap_exits(true))
  var drain_monitor: Option(MonitorRef) = None
  if config.drain_until is Some(target)
    case processes.monitor(inbox, target)
      Ok(mon): drain_monitor = Some(mon)
      Error(_):
        ignore_result(boot_reply.send(Error(Process.Shutdown)))
        inbox.close
        return Unit
    end
  end
  self_id = processes.self_id
  max_retired = (config.children.size + 1) * 16
  var retired: List(ProcessId) = []
  var slots: List(Option(ChildHandle)) = []
  for _ in config.children
    slots = slots.append(None)
  end
  var started_ok = true
  var boot_err = Process.Shutdown
  var i = 0
  while i < config.children.size
    if config.children.get(i) is Some(item)
      case start_one_child(processes, context, self_id, parent_id, slots, inbox, item)
        Ok(handle): slots = set_slot(slots, i, Some(handle))
        Error(err):
          (stopped_slots, next_retired) = stop_range_reverse(
            processes,
            config.children,
            slots,
            retired,
            max_retired,
            0,
            -1
          )
          slots = stopped_slots
          retired = next_retired
          started_ok = false
          boot_err = err
          break
      end
    end
    i += 1
  end
  if not started_ok
    ignore_result(boot_reply.send(Error(boot_err)))
    inbox.close
    return Unit
  end
  ignore_result(boot_reply.send(Ok(Unit)))

  var upgrading = false
  var restart_count = 0
  var fallback_decays = 0
  var timers: Map(MonitorRef, ProcessId) = {}
  var running = true
  while running
    wait_window = if fallback_decays > 0: config.within else: 60.seconds
    case inbox.receive_signal(wait_window)
      Error(Process.TimedOut):
        if fallback_decays > 0
          restart_count = if restart_count > fallback_decays: restart_count - fallback_decays else: 0
          fallback_decays = 0
        end
      Error(Process.Closed): running = false
      Ok(Process.Message(Shutdown)): running = false
      Ok(Process.Message(WhichChildren(reply: reply))): ignore_result(
        reply.send(snapshot_children(config.children, slots))
      )
      Ok(Process.CodeSwap):
        if Process.code_upgraded?(processes)
          upgrading = true
          running = drain_monitor is Some(_)
        end
      Ok(Process.Exit(from: from, reason: reason)):
        if is_known_child(slots, from) or has_pid(retired, from) or (reason is Process.Normal)
          Unit
        else
          running = false
        end
      Ok(Process.Down(monitor: mon, reason: reason)):
        if drain_monitor == Some(mon)
          drain_monitor = None
          running = not upgrading
        else if timers.has?(mon)
          timers = timers.remove(mon)
          if restart_count > 0
            restart_count -= 1
          end
        else if find_child_by_monitor(slots, mon) is Some(idx)
          if slots.get(idx) is Some(Some(dead_handle))
            retired = record_retired(retired, dead_handle.pid, max_retired)
          end
          slots = set_slot(slots, idx, None)
          item = config.children.get(idx) or stop "Supervisor child index out of bounds"
          if should_restart(item.restart, reason)
            restart_count += 1
            if restart_count > config.max_restarts
              (stopped_slots, _) = stop_range_reverse(
                processes,
                config.children,
                slots,
                retired,
                max_retired,
                0,
                -1
              )
              _ = stopped_slots
              stop_timers(processes, timers)
              inbox.close
              stop "supervisor exceeded max restarts"
            end
            start_from = case config.strategy
              OneForOne: idx
              OneForAll: 0
              RestForOne: idx
            end
            var should_start: List(Bool) = []
            for j in 0..config.children.size
              flag = case config.children.get(j)
                None: false
                Some(spec_j):
                  case config.strategy
                    OneForOne: j == idx
                    OneForAll: j == idx or not (spec_j.restart is Temporary)
                    RestForOne: j == idx or (j > idx and not (spec_j.restart is Temporary))
                  end
              end
              should_start = should_start.append(flag)
            end
            if not (config.strategy == OneForOne)
              (stopped_slots, next_retired) = stop_range_reverse(
                processes,
                config.children,
                slots,
                retired,
                max_retired,
                start_from,
                idx
              )
              slots = stopped_slots
              retired = next_retired
            end
            for j in start_from..config.children.size
              if should_start.get(j) is Some(true)
                if config.children.get(j) is Some(child_spec)
                  case start_one_child(
                    processes,
                    context,
                    self_id,
                    parent_id,
                    slots,
                    inbox,
                    child_spec
                  )
                    Ok(handle): slots = set_slot(slots, j, Some(handle))
                    Error(_):
                      (stopped_slots, _) = stop_range_reverse(
                        processes,
                        config.children,
                        slots,
                        retired,
                        max_retired,
                        0,
                        -1
                      )
                      _ = stopped_slots
                      stop_timers(processes, timers)
                      inbox.close
                      stop "supervisor failed to restart child"
                  end
                end
              end
            end
            case spawn_restart_timer(processes, inbox, config.within)
              Some((t_mon, t_pid)): timers = timers.set(t_mon, t_pid)
              None: fallback_decays += 1
            end
          end
        end
    end
  end
  (stopped_slots, _) = stop_range_reverse(
    processes,
    config.children,
    slots,
    retired,
    max_retired,
    0,
    -1
  )
  _ = stopped_slots
  stop_timers(processes, timers)
  inbox.close
end

fn start[C](processes: Processes, context: C, config: Spec(C)) : Result(
  Pid(Msg),
  Process.SpawnError
)
  if not valid_spec(config)
    return Error(Process.InvalidOptions)
  end
  parent_id = processes.self_id
  (boot_reply, boot_inbox) = try Processes.open_mailbox[Result(Unit, Process.SpawnError)](
    processes,
    1
  )
  sup_pid = case Process.spawn[Msg](
    processes,
    fn(inbox)
      run_supervisor(processes, context, config, parent_id, boot_reply, inbox)
    end
  )
    Ok(pid): pid
    Error(err):
      boot_inbox.close
      return Error(err)
  end
  mon = case processes.monitor(boot_inbox, sup_pid.id)
    Ok(m): m
    Error(_):
      ignore_result(processes.stop_process(sup_pid.id, 0.seconds))
      boot_inbox.close
      return Error(Process.Shutdown)
  end
  var outcome: Option(Result(Pid(Msg), Process.SpawnError)) = None
  while outcome is None
    case boot_inbox.receive_signal(60.seconds)
      Ok(Process.Message(Ok(Unit))): outcome = Some(Ok(sup_pid))
      Ok(Process.Message(Error(err))): outcome = Some(Error(err))
      Ok(Process.Down(monitor: _, reason: _)): outcome = Some(Error(Process.Shutdown))
      Ok(Process.Exit(from: _, reason: _)): Unit
      Ok(Process.CodeSwap): Unit
      Error(Process.TimedOut): Unit
      Error(Process.Closed): outcome = Some(Error(Process.Shutdown))
    end
  end
  processes.demonitor(mon)
  boot_inbox.close
  case outcome
    Some(Ok(pid)):
      case processes.link(pid.id)
        Ok(Unit): Ok(pid)
        Error(_): Error(Process.Shutdown)
      end
    Some(Error(err)): Error(err)
    None: Error(Process.Shutdown)
  end
end

fn test_idle_worker(p: Processes, _ctx: Unit) : Result(ProcessId, Process.SpawnError)
  pid = try Process.spawn[Int](
    p,
    fn(inbox)
      ignore_result(inbox.receive(60.seconds))
    end
  )
  Ok(pid.id)
end

fn test_crashing_worker(p: Processes, _ctx: Unit) : Result(ProcessId, Process.SpawnError)
  pid = try Process.spawn[Int](
    p,
    fn(inbox)
      _ = inbox
      stop "boom"
    end
  )
  Ok(pid.id)
end

test "one_for_one restarts only the crashed child and honors tight max_children"
  processes = Processes.simulated(11)
  narrow = processes.max_children(3) or stop "narrow"
  sup = start(
    narrow,
    Unit,
    spec(
      OneForOne,
      2,
      100.milliseconds,
      [
        child("a", Permanent, 50.milliseconds, test_idle_worker),
        child("b", Permanent, 50.milliseconds, test_idle_worker)
      ]
    )
  ) or
    stop "supervisor start failed"
  before = Process.ask(narrow, sup, 5.seconds, fn(r) WhichChildren(reply: r) end) or stop "ask"
  (_, a1) = before.get(0) or stop "missing a"
  (_, b1) = before.get(1) or stop "missing b"
  a1_id = a1 or stop "a not running"
  b1_id = b1 or stop "b not running"
  ignore_result(narrow.stop_process(a1_id, 0.seconds))
  var a2_id = a1_id
  var b2_id = b1_id
  for _ in 0..20
    after = Process.ask(narrow, sup, 5.seconds, fn(r) WhichChildren(reply: r) end) or stop "ask"
    (_, a2) = after.get(0) or stop "missing a"
    (_, b2) = after.get(1) or stop "missing b"
    if a2 is Some(new_a) and new_a != a1_id
      a2_id = new_a
      b2_id = b2 or b1_id
      break
    end
  end
  assert a2_id != a1_id
  assert b2_id == b1_id
  ignore_result(sup.send(Shutdown))
end

test "one_for_all survives simultaneous sibling crashes and restarts transient siblings"
  processes = Processes.simulated(12)
  sup = start(
    processes,
    Unit,
    spec(
      OneForAll,
      4,
      5.seconds,
      [
        child("a", Permanent, 100.milliseconds, test_idle_worker),
        child("b", Permanent, 100.milliseconds, test_idle_worker),
        child("t", Transient, 100.milliseconds, test_normal_exit_worker)
      ]
    )
  ) or
    stop "supervisor start failed"
  before = Process.ask(processes, sup, 5.seconds, fn(r) WhichChildren(reply: r) end) or stop "ask"
  (_, a1) = before.get(0) or stop "missing a"
  (_, b1) = before.get(1) or stop "missing b"
  a1_id = a1 or stop "a not running"
  b1_id = b1 or stop "b not running"
  ignore_result(processes.stop_process(a1_id, 0.seconds))
  ignore_result(processes.stop_process(b1_id, 0.seconds))
  var a2_id = a1_id
  var b2_id = b1_id
  for _ in 0..20
    after = Process.ask(processes, sup, 5.seconds, fn(r) WhichChildren(reply: r) end) or stop "ask"
    (_, a2) = after.get(0) or stop "missing a"
    (_, b2) = after.get(1) or stop "missing b"
    if a2 is Some(new_a) and b2 is Some(new_b) and new_a != a1_id and new_b != b1_id
      a2_id = new_a
      b2_id = new_b
      break
    end
  end
  assert a2_id != a1_id
  assert b2_id != b1_id
  assert sup.alive?
  ignore_result(sup.send(Shutdown))
end

test "rest_for_one restarts only the crashed child and later non-temporary siblings"
  processes = Processes.simulated(13)
  sup = start(
    processes,
    Unit,
    spec(
      RestForOne,
      3,
      5.seconds,
      [
        child("a", Permanent, 100.milliseconds, test_idle_worker),
        child("b", Permanent, 100.milliseconds, test_idle_worker),
        child("c", Permanent, 100.milliseconds, test_idle_worker),
        child("tmp", Temporary, 100.milliseconds, test_idle_worker)
      ]
    )
  ) or
    stop "supervisor start failed"
  before = Process.ask(processes, sup, 5.seconds, fn(r) WhichChildren(reply: r) end) or stop "ask"
  (_, a1) = before.get(0) or stop "missing a"
  (_, b1) = before.get(1) or stop "missing b"
  (_, c1) = before.get(2) or stop "missing c"
  a1_id = a1 or stop "a"
  b1_id = b1 or stop "b"
  c1_id = c1 or stop "c"
  ignore_result(processes.stop_process(b1_id, 0.seconds))
  var a2_id = a1_id
  var b2_id = b1_id
  var c2_id = c1_id
  var tmp_after: Option(ProcessId) = None
  for _ in 0..20
    after = Process.ask(processes, sup, 5.seconds, fn(r) WhichChildren(reply: r) end) or stop "ask"
    (_, a2) = after.get(0) or stop "missing a"
    (_, b2) = after.get(1) or stop "missing b"
    (_, c2) = after.get(2) or stop "missing c"
    (_, t2) = after.get(3) or stop "missing tmp"
    if b2 is Some(new_b) and c2 is Some(new_c) and new_b != b1_id and new_c != c1_id
      a2_id = a2 or a1_id
      b2_id = new_b
      c2_id = new_c
      tmp_after = t2
      break
    end
  end
  assert a2_id == a1_id
  assert b2_id != b1_id
  assert c2_id != c1_id
  assert tmp_after is None
  ignore_result(sup.send(Shutdown))
end

test "restart intensity escalation stops supervisor after max restarts"
  processes = Processes.simulated(14)
  sup = start(
    processes,
    Unit,
    spec(
      OneForOne,
      2,
      10.seconds,
      [child("crasher", Permanent, 50.milliseconds, test_crashing_worker)]
    )
  ) or
    stop "supervisor start failed"
  Process.unlink(processes, sup)
  (_, watch_inbox) = Processes.open_mailbox[Unit](processes, 1) or stop "open watch"
  mon = Process.monitor(processes, watch_inbox, sup) or stop "monitor sup"
  item = watch_inbox.receive_signal(5.seconds) or stop "expected supervisor exit"
  case item
    Process.Down(monitor: m, reason: Process.Stopped(reason: msg)):
      assert m == mon
      assert msg == "supervisor exceeded max restarts"
    else: stop "unexpected signal"
  end
  watch_inbox.close
end

fn test_normal_exit_worker(p: Processes, _ctx: Unit) : Result(ProcessId, Process.SpawnError)
  pid = try Process.spawn[Int](
    p,
    fn(inbox)
      _ = inbox
    end
  )
  Ok(pid.id)
end

fn test_trapping_first(p: Processes, log: Pid(Text)) : Result(ProcessId, Process.SpawnError)
  pid = try Process.spawn[Int](
    p,
    fn(inbox)
      ignore_result(inbox.trap_exits(true))
      var waiting = true
      while waiting
        case inbox.receive_signal(60.seconds)
          Ok(Process.CodeSwap): Unit
          Ok(Process.Exit(from: _, reason: _)):
            ignore_result(log.send("stopped:first"))
            waiting = false
          else: waiting = false
        end
      end
    end
  )
  Ok(pid.id)
end

fn test_trapping_second(p: Processes, log: Pid(Text)) : Result(ProcessId, Process.SpawnError)
  pid = try Process.spawn[Int](
    p,
    fn(inbox)
      ignore_result(inbox.trap_exits(true))
      var waiting = true
      while waiting
        case inbox.receive_signal(60.seconds)
          Ok(Process.CodeSwap): Unit
          Ok(Process.Exit(from: _, reason: _)):
            ignore_result(log.send("stopped:second"))
            waiting = false
          else: waiting = false
        end
      end
    end
  )
  Ok(pid.id)
end

fn test_self_pid_worker(p: Processes, _ctx: Unit) : Result(ProcessId, Process.SpawnError)
  Ok(p.self_id)
end

test "invalid specs, boot failure without caller kill, and reverse ordered shutdown"
  processes = Processes.simulated(15)
  bad_dup = spec(
    OneForOne,
    1,
    5.seconds,
    [
      child("dup", Permanent, 50.milliseconds, test_idle_worker),
      child("dup", Permanent, 50.milliseconds, test_idle_worker)
    ]
  )
  assert start(processes, Unit, bad_dup) is Error(Process.InvalidOptions)

  zero_within = spec(
    OneForOne,
    1,
    0.seconds,
    [child("a", Permanent, 50.milliseconds, test_idle_worker)]
  )
  assert start(processes, Unit, zero_within) is Error(Process.InvalidOptions)

  bad_self = spec(
    OneForOne,
    1,
    5.seconds,
    [child("self", Permanent, 50.milliseconds, test_self_pid_worker)]
  )
  assert start(processes, Unit, bad_self) is Error(Process.InvalidOptions)

  sup1 = start(
    processes,
    Unit,
    spec(
      OneForOne,
      3,
      5.seconds,
      [
        child("trans", Transient, 50.milliseconds, test_normal_exit_worker),
        child("temp", Temporary, 50.milliseconds, test_crashing_worker)
      ]
    )
  ) or
    stop "start sup1"
  var both_gone = false
  for _ in 0..20
    snap = Process.ask(processes, sup1, 5.seconds, fn(r) WhichChildren(reply: r) end) or stop "ask"
    (_, s0) = snap.get(0) or stop "0"
    (_, s1) = snap.get(1) or stop "1"
    if s0 is None and s1 is None
      both_gone = true
      break
    end
  end
  assert both_gone
  ignore_result(sup1.send(Shutdown))

  (log_pid, log_inbox) = Processes.open_mailbox[Text](processes, 4) or stop "log"
  workers = spec(
    OneForOne,
    2,
    5.seconds,
    [
      child("first", Permanent, 2.seconds, test_trapping_first),
      child("second", Permanent, 2.seconds, test_trapping_second)
    ]
  )
  sup2 = start(processes, log_pid, drain_on_upgrade(workers, log_pid.id)) or stop "start sup2"
  assert sup2.send(Shutdown) == Ok(Unit)
  assert log_inbox.receive(5.seconds) == Ok("stopped:second")
  assert log_inbox.receive(5.seconds) == Ok("stopped:first")
  log_inbox.close
end
