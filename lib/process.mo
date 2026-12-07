module Process
expose AskError(..),
default_options,
spawn,
spawn_linked,
with_mailbox,
ask,
monitor,
link,
unlink,
stop_process,
swap,
code_upgraded?

enum AskError
  SendFailed(Process.SendError)
  AskTimedOut
  WorkerExited(Process.ExitReason)
  SpawnFailed(Process.SpawnError)
  MonitorFailed(Process.ProcessError)
end

fn default_options() : Process.SpawnOptions
  Process.SpawnOptions(mailbox_capacity: 256, max_heap_bytes: 1073741824)
end

fn spawn[T](processes: Processes, worker: fn(Mailbox(T)) : Unit) : Result(
  Pid(T),
  Process.SpawnError
)
  processes.spawn(default_options(), worker)
end

fn spawn_linked[T](processes: Processes, worker: fn(Mailbox(T)) : Unit) : Result(
  Pid(T),
  Process.SpawnError
)
  processes.spawn_linked(default_options(), worker)
end

fn with_mailbox[T, U](processes: Processes, capacity: Int, run: fn(Pid(T), Mailbox(T)) : U) : Result(
  U,
  Process.SpawnError
)
  case Processes.open_mailbox[T](processes, capacity)
    Error(err): Error(err)
    Ok((pid, inbox)):
      value = run(pid, inbox)
      inbox.close
      Ok(value)
  end
end

fn monitor[T, U](processes: Processes, inbox: Mailbox(T), target: Pid(U)) : Result(
  MonitorRef,
  Process.ProcessError
)
  processes.monitor(inbox, target.id)
end

fn link[T](processes: Processes, target: Pid(T)) : Result(Unit, Process.ProcessError)
  processes.link(target.id)
end

fn unlink[T](processes: Processes, target: Pid(T)) : Unit
  processes.unlink(target.id)
end

fn stop_process[T](processes: Processes, target: Pid(T), timeout: Duration) : Result(
  Unit,
  Process.ProcessError
)
  processes.stop_process(target.id, timeout)
end

fn swap[T, U](inbox: Mailbox(T), next_loop: fn(Mailbox(T), U) : Unit, state: U) : Result(
  Unit,
  Process.SwapError
)
  inbox.swap(next_loop, state)
end

fn code_upgraded?(processes: Processes) : Bool
  processes.code_upgraded?
end

fn ask[T, U](processes: Processes, target: Pid(T), timeout: Duration, build_msg: fn(Pid(U)) : T) : Result(
  U,
  AskError
)
  if timeout < 0.seconds
    stop "negative timeout duration"
  end
  case Processes.open_mailbox[U](processes, 1)
    Error(err): Error(SpawnFailed(err))
    Ok((reply, inbox)):
      result = case processes.monitor(inbox, target.id)
        Error(err): Error(MonitorFailed(err))
        Ok(mon):
          outcome = case target.send(build_msg(reply))
            Error(err): Error(SendFailed(err))
            Ok(Unit):
              var reply_outcome: Option(Result(U, AskError)) = None
              while reply_outcome is None
                case inbox.receive_signal(timeout)
                  Ok(Process.Message(value)): reply_outcome = Some(Ok(value))
                  Ok(Process.CodeSwap): Unit
                  Ok(Process.Down(monitor: _, reason: reason)):
                    reply_outcome = Some(
                      case inbox.receive(0.seconds)
                        Ok(value): Ok(value)
                        Error(_): Error(WorkerExited(reason))
                      end
                    )
                  Ok(Process.Exit(from: _, reason: reason)):
                    reply_outcome = Some(
                      case inbox.receive(0.seconds)
                        Ok(value): Ok(value)
                        Error(_): Error(WorkerExited(reason))
                      end
                    )
                  Error(Process.TimedOut): reply_outcome = Some(Error(AskTimedOut))
                  Error(Process.Closed): reply_outcome = Some(Error(WorkerExited(Process.Killed)))
                end
              end
              reply_outcome or Error(AskTimedOut)
          end
          processes.demonitor(mon)
          outcome
      end
      inbox.close
      result
  end
end

test "default spawn options bound the mailbox and heap"
  options = default_options()
  assert options.mailbox_capacity == 256
  assert options.max_heap_bytes == 1073741824
end

enum TestReq
  Ping(reply: Pid(Text))
  ReplyThenExit(reply: Pid(Int))
  DelegateThenExit(reply: Pid(Text))
  CrashNow
  HoldAndLateReply(reply: Pid(Int), done: Pid(Process.SendError))
end

test "ask handles reply-then-exit FIFO, delegated replies, mid-request crash, and timeout cleanup"
  processes = Processes.simulated(101)
  helper = spawn[Pid(Text)](
    processes,
    fn(inbox)
      case inbox.receive(60.seconds)
        Ok(r):
          case r.send("delegated-ok")
            Ok(_): Unit
            Error(_): Unit
          end
        Error(_): Unit
      end
    end
  ) or
    stop "spawn helper"

  worker = spawn[TestReq](
    processes,
    fn(inbox)
      var running = true
      while running
        case inbox.receive(60.seconds)
          Ok(Ping(reply: r)):
            case r.send("pong")
              Ok(_): Unit
              Error(_): Unit
            end
          Ok(ReplyThenExit(reply: r)):
            case r.send(99)
              Ok(_): Unit
              Error(_): Unit
            end
            running = false
          Ok(DelegateThenExit(reply: r)):
            case helper.send(r)
              Ok(_): Unit
              Error(_): Unit
            end
            running = false
          Ok(CrashNow): stop "worker boom"
          Ok(HoldAndLateReply(reply: r, done: d)):
            case inbox.receive(200.milliseconds)
              Ok(_): Unit
              Error(_): Unit
            end
            case r.send(7)
              Ok(_): Unit
              Error(err):
                case d.send(err)
                  Ok(_): Unit
                  Error(_): Unit
                end
            end
          Error(_): running = false
        end
      end
    end
  ) or
    stop "spawn worker"

  assert ask(processes, worker, 5.seconds, fn(r) Ping(reply: r) end) == Ok("pong")

  (done_pid, done_inbox) = Processes.open_mailbox[Process.SendError](processes, 4) or stop "open"
  timed = ask(
    processes,
    worker,
    50.milliseconds,
    fn(r)
      HoldAndLateReply(reply: r, done: done_pid)
    end
  )
  assert timed == Error(AskTimedOut)
  late_err = done_inbox.receive(5.seconds) or stop "expected late send error"
  assert late_err == Process.Dead
  done_inbox.close

  assert ask(processes, worker, 5.seconds, fn(r) ReplyThenExit(reply: r) end) == Ok(99)
  assert ask(processes, worker, 5.seconds, fn(r) Ping(reply: r) end) ==
    Error(SendFailed(Process.Dead))

  delegator = spawn[TestReq](
    processes,
    fn(inbox)
      case inbox.receive(5.seconds)
        Ok(DelegateThenExit(reply: r)):
          case helper.send(r)
            Ok(_): Unit
            Error(_): Unit
          end
        else: Unit
      end
    end
  ) or
    stop "spawn delegator"
  delegated = ask(processes, delegator, 5.seconds, fn(r) DelegateThenExit(reply: r) end)
  assert delegated == Ok("delegated-ok") or delegated == Error(WorkerExited(Process.Normal))

  crasher = spawn[TestReq](
    processes,
    fn(inbox)
      case inbox.receive(5.seconds)
        Ok(CrashNow): stop "mid-request boom"
        else: Unit
      end
    end
  ) or
    stop "spawn crasher"
  crashed = ask[TestReq, Int](processes, crasher, 30.seconds, fn(_r) CrashNow end)
  assert crashed == Error(WorkerExited(Process.Stopped(reason: "mid-request boom")))
end

test "with_mailbox, link, unlink, stop_process ownership, and backpressure"
  processes = Processes.simulated(102)
  assert with_mailbox[Int, Int](processes, 0, fn(_p, _m) 1 end) == Error(Process.InvalidOptions)

  (closed_pid, val) = with_mailbox[Int, (Pid(Int), Int)](
    processes,
    4,
    fn(p, m)
      assert p.send(42) == Ok(Unit)
      v = m.receive(1.second) or stop "recv"
      (p, v)
    end
  ) or
    stop "with_mailbox failed"
  assert val == 42
  assert closed_pid.send(1) == Error(Process.Dead)

  assert processes.stop_process(processes.self_id, 0.seconds) == Error(Process.NotOwner)

  (sig_pid, sig_inbox) = Processes.open_mailbox[Int](processes, 4) or stop "sig"
  _ = sig_pid
  assert sig_inbox.trap_exits(true) == Ok(Unit)
  linked_crasher = spawn[Int](
    processes,
    fn(inbox)
      case inbox.receive(5.seconds)
        Ok(_): stop "linked-boom"
        Error(_): Unit
      end
    end
  ) or
    stop "spawn linked_crasher"
  assert link(processes, linked_crasher) == Ok(Unit)
  assert linked_crasher.send(1) == Ok(Unit)
  case sig_inbox.receive_signal(5.seconds)
    Ok(Process.Exit(from: from, reason: Process.Stopped(reason: "linked-boom"))): assert from ==
      linked_crasher.id
    else: stop "expected trapped Exit from linked_crasher"
  end

  unlinked_crasher = spawn_linked[Int](
    processes,
    fn(inbox)
      case inbox.receive(5.seconds)
        Ok(_): stop "unlinked-boom"
        Error(_): Unit
      end
    end
  ) or
    stop "spawn unlinked_crasher"
  unlink(processes, unlinked_crasher)
  assert unlinked_crasher.send(1) == Ok(Unit)
  assert sig_inbox.receive_signal(50.milliseconds) == Error(Process.TimedOut)
  sig_inbox.close

  narrow = processes.max_children(1) or stop "narrow"
  sibling_scope = processes.max_children(1) or stop "sibling_scope"
  assert narrow.max_children(2) is Error(Process.InvalidOptions)
  w1 = spawn[Int](
    narrow,
    fn(inbox)
      case inbox.receive(60.seconds)
        Ok(_): Unit
        Error(_): Unit
      end
    end
  ) or
    stop "spawn w1"
  assert spawn[Int](narrow, fn(_in) Unit end) is Error(Process.TooManyChildren)
  assert stop_process(sibling_scope, w1, 0.seconds) == Error(Process.NotOwner)
  assert stop_process(processes, w1, -1.millisecond) == Error(Process.InvalidTimeout)
  assert stop_process(narrow, w1, 0.seconds) == Ok(Unit)
  assert stop_process(narrow, w1, 0.seconds) == Error(Process.NotAlive)
  w2 = spawn[Int](narrow, fn(_in) Unit end) or stop "slot reclaimed"
  _ = w2

  (grace_pid, grace_inbox) = Processes.open_mailbox[Text](processes, 4) or stop "grace"
  trapper = spawn[Int](
    processes,
    fn(inbox)
      case inbox.trap_exits(true)
        Ok(_): Unit
        Error(_): Unit
      end
      case grace_pid.send("ready")
        Ok(_): Unit
        Error(_): Unit
      end
      case inbox.receive_signal(60.seconds)
        Ok(Process.Exit(from: _, reason: Process.Stopped(reason: "shutdown"))):
          case grace_pid.send("cleaned up")
            Ok(_): Unit
            Error(_): Unit
          end
        else: Unit
      end
    end
  ) or
    stop "spawn trapper"
  assert grace_inbox.receive(5.seconds) == Ok("ready")
  assert stop_process(processes, trapper, 5.seconds) == Ok(Unit)
  assert grace_inbox.receive(5.seconds) == Ok("cleaned up")
  grace_inbox.close

  stubborn = spawn[Int](
    processes,
    fn(inbox)
      case inbox.trap_exits(true)
        Ok(_): Unit
        Error(_): Unit
      end
      var i = 0
      while i < 3
        case inbox.receive(60.seconds)
          Ok(_): Unit
          Error(_): Unit
        end
        i += 1
      end
    end
  ) or
    stop "spawn stubborn"
  assert stop_process(processes, stubborn, 50.milliseconds) == Ok(Unit)
  assert not stubborn.alive?
end
