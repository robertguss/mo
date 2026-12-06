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
stop_process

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

fn ask[T, U](processes: Processes, target: Pid(T), timeout: Duration, build_msg: fn(Pid(U)) : T) : Result(
  U,
  AskError
)
  case Processes.open_mailbox[U](processes, 1)
    Error(err): Error(SpawnFailed(err))
    Ok((reply, inbox)):
      result = case processes.monitor(inbox, target.id)
        Error(err): Error(MonitorFailed(err))
        Ok(mon):
          outcome = case target.send(build_msg(reply))
            Error(err): Error(SendFailed(err))
            Ok(Unit):
              case inbox.receive_signal(timeout)
                Ok(Process.Message(value)): Ok(value)
                Ok(Process.Down(monitor: _, reason: reason)): Error(WorkerExited(reason))
                Ok(Process.Exit(from: _, reason: reason)): Error(WorkerExited(reason))
                Error(Process.TimedOut): Error(AskTimedOut)
                Error(Process.Closed): Error(WorkerExited(Process.Killed))
              end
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

test "ask failures preserve the operation and exit reason"
  assert SendFailed(Process.Dead) != MonitorFailed(Process.NotAlive)
  assert WorkerExited(Process.Stopped(reason: "shutdown")) != WorkerExited(Process.Killed)
  assert AskTimedOut != SpawnFailed(Process.Shutdown)
end
