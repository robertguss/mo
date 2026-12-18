module PubSub
expose PubSubCmd(..), start, child_spec, subscribe, unsubscribe, publish, subscriber_count, shutdown
use Process
use Supervisor

enum PubSubCmd(Msg)
  Subscribe(topic: Text, subscriber: Pid(Msg), reply: Pid(Unit))
  Unsubscribe(topic: Text, subscriber: Pid(Msg))
  Publish(topic: Text, message: Msg)
  SubscriberCount(topic: Text, reply: Pid(Int))
  StopPubSub(reply: Pid(Unit))
end

struct PubSubState(Msg)
  by_topic: Map(Text, Map(ProcessId, (Pid(Msg), MonitorRef)))
  by_monitor: Map(MonitorRef, (Text, ProcessId))
end

fn ignore_res[T, E](res: Result(T, E)) : Unit
  case res
    Ok(_): Unit
    Error(_): Unit
  end
end

fn empty_state[Msg]() : PubSubState(Msg)
  PubSubState(by_topic: {}, by_monitor: {})
end

fn demonitor_all(processes: Processes, by_monitor: Map(MonitorRef, (Text, ProcessId))) : Unit
  for (mon, _) in by_monitor.entries
    processes.demonitor(mon)
  end
end

fn remove_from_topic[Msg](
  by_topic: Map(Text, Map(ProcessId, (Pid(Msg), MonitorRef))),
  topic: Text,
  pid: ProcessId
) : Map(Text, Map(ProcessId, (Pid(Msg), MonitorRef)))
  case by_topic.get(topic)
    None: by_topic
    Some(subs):
      next_subs = subs.remove(pid)
      if next_subs.empty?
        by_topic.remove(topic)
      else
        by_topic.set(topic, next_subs)
      end
  end
end

fn pubsub_loop_state[Msg](inbox: Mailbox(PubSubCmd(Msg)), state: (Processes, PubSubState(Msg))) : Unit
  (processes, initial_state) = state
  var ps = initial_state
  var running = true
  while running
    case inbox.receive_signal(60.seconds)
      Error(Process.TimedOut): Unit
      Error(Process.Closed): running = false
      Ok(Process.Exit(from: _, reason: _)): Unit
      Ok(Process.CodeSwap):
        case Process.swap(inbox, pubsub_loop_state[Msg], (processes, ps))
          Ok(_): Unit
          Error(_):
            demonitor_all(processes, ps.by_monitor)
            ps = empty_state[Msg]()
            running = false
        end
      Ok(Process.Down(monitor: mon, reason: _)):
        if ps.by_monitor.get(mon) is Some((topic, pid))
          ps.by_monitor = ps.by_monitor.remove(mon)
          ps.by_topic = remove_from_topic(ps.by_topic, topic, pid)
        end
      Ok(Process.Message(cmd)):
        case cmd
          Subscribe(topic: topic, subscriber: sub, reply: reply):
            topic_subs = ps.by_topic.get(topic) or {}
            already = topic_subs.get(sub.id) is Some(_)
            if not already and processes.alive?(sub.id)
              case Process.monitor(processes, inbox, sub)
                Ok(mon):
                  if processes.alive?(sub.id)
                    ps.by_topic = ps.by_topic.set(topic, topic_subs.set(sub.id, (sub, mon)))
                    ps.by_monitor = ps.by_monitor.set(mon, (topic, sub.id))
                  else
                    processes.demonitor(mon)
                  end
                Error(_): Unit
              end
            end
            ignore_res(reply.send(Unit))
          Unsubscribe(topic: topic, subscriber: sub):
            if ps.by_topic.get(topic) is Some(topic_subs)
              if topic_subs.get(sub.id) is Some((_, mon))
                processes.demonitor(mon)
                ps.by_monitor = ps.by_monitor.remove(mon)
                ps.by_topic = remove_from_topic(ps.by_topic, topic, sub.id)
              end
            end
          Publish(topic: topic, message: message):
            if ps.by_topic.get(topic) is Some(topic_subs)
              var next_subs = topic_subs
              var changed = false
              for (pid, (sub, mon)) in topic_subs.entries
                case sub.send(message)
                  Ok(_) | Error(Process.Full) | Error(Process.TooLarge): Unit
                  Error(Process.Dead):
                    processes.demonitor(mon)
                    next_subs = next_subs.remove(pid)
                    ps.by_monitor = ps.by_monitor.remove(mon)
                    changed = true
                end
              end
              if changed
                ps.by_topic = if next_subs.empty?
                  ps.by_topic.remove(topic)
                else
                  ps.by_topic.set(topic, next_subs)
                end
              end
            end
          SubscriberCount(topic: topic, reply: reply):
            count = case ps.by_topic.get(topic)
              Some(subs): subs.size
              None: 0
            end
            ignore_res(reply.send(count))
          StopPubSub(reply: reply):
            demonitor_all(processes, ps.by_monitor)
            ps = empty_state[Msg]()
            running = false
            ignore_res(reply.send(Unit))
        end
    end
  end
  inbox.close
end

fn start[Msg](processes: Processes) : Result(Pid(PubSubCmd(Msg)), Process.SpawnError)
  Process.spawn[PubSubCmd(Msg)](
    processes,
    fn(inbox)
      pubsub_loop_state(inbox, (processes, empty_state[Msg]()))
    end
  )
end

fn child_spec[Msg, C](id: Text, on_started: fn(C, Pid(PubSubCmd(Msg))) : Unit) : Supervisor
  .ChildSpec(C)
  Supervisor.child[C](
    id,
    Supervisor.Permanent,
    2.seconds,
    fn(procs, ctx)
      pid = try start[Msg](procs)
      on_started(ctx, pid)
      Ok(pid.id)
    end
  )
end

fn subscribe[Msg](
  processes: Processes,
  broker: Pid(PubSubCmd(Msg)),
  topic: Text,
  subscriber: Pid(Msg)
) : Result(Unit, Process.AskError)
  Process.ask[PubSubCmd(Msg), Unit](
    processes,
    broker,
    5.seconds,
    fn(reply) Subscribe(topic: topic, subscriber: subscriber, reply: reply) end
  )
end

fn unsubscribe[Msg](broker: Pid(PubSubCmd(Msg)), topic: Text, subscriber: Pid(Msg)) : Result(
  Unit,
  Process.SendError
)
  broker.send(Unsubscribe(topic: topic, subscriber: subscriber))
end

fn publish[Msg](broker: Pid(PubSubCmd(Msg)), topic: Text, message: Msg) : Result(
  Unit,
  Process.SendError
)
  broker.send(Publish(topic: topic, message: message))
end

fn subscriber_count[Msg](processes: Processes, broker: Pid(PubSubCmd(Msg)), topic: Text) : Result(
  Int,
  Process.AskError
)
  Process.ask[PubSubCmd(Msg), Int](
    processes,
    broker,
    5.seconds,
    fn(reply) SubscriberCount(topic: topic, reply: reply) end
  )
end

fn shutdown[Msg](processes: Processes, broker: Pid(PubSubCmd(Msg))) : Bool
  case Process.ask[PubSubCmd(Msg), Unit](
    processes,
    broker,
    5.seconds,
    fn(reply) StopPubSub(reply: reply) end
  )
    Ok(Unit): true
    Error(_): false
  end
end

test "PubSub prunes dead subscribers and isolates topics"
  procs = Processes.simulated(42)
  broker = start[Text](procs) or stop "broker"
  (sub1_pid, sub1_mb) = Processes.open_mailbox[Text](procs, 8) or stop "sub1"
  assert subscribe(procs, broker, "news", sub1_pid) == Ok(Unit)
  assert subscribe(procs, broker, "news", sub1_pid) == Ok(Unit)
  assert subscribe(procs, broker, "alerts", sub1_pid) == Ok(Unit)
  assert subscriber_count(procs, broker, "news") == Ok(1)
  assert subscriber_count(procs, broker, "alerts") == Ok(1)
  assert subscriber_count(procs, broker, "empty") == Ok(0)

  worker_pid = Process.spawn[Text](
    procs,
    fn(mb)
      ignore_res(mb.receive(10.milliseconds))
      mb.close
    end
  ) or
    stop "worker"
  assert subscribe(procs, broker, "news", worker_pid) == Ok(Unit)
  assert subscriber_count(procs, broker, "news") == Ok(2)

  assert publish(broker, "news", "hello") == Ok(Unit)
  assert sub1_mb.receive(1.second) == Ok("hello")

  ignore_res(procs.stop_process(worker_pid.id, 1.second))
  var pruned = false
  var tries = 0
  while tries < 20 and not pruned
    if subscriber_count(procs, broker, "news") == Ok(1)
      pruned = true
    else
      ignore_res(sub1_mb.receive(10.milliseconds))
    end
    tries += 1
  end
  assert pruned

  assert unsubscribe(broker, "news", sub1_pid) == Ok(Unit)
  assert subscriber_count(procs, broker, "news") == Ok(0)
  assert subscriber_count(procs, broker, "alerts") == Ok(1)
  assert publish(broker, "news", "ignored") == Ok(Unit)
  assert publish(broker, "alerts", "ping") == Ok(Unit)
  assert sub1_mb.receive(1.second) == Ok("ping")

  sub1_mb.close
  assert shutdown(procs, broker)
end
