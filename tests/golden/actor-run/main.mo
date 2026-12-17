module Main
use Process

enum CounterMsg
  Add(amount: Int, reply: Pid(Int))
  Current(reply: Pid(Int))
  Quit
end

fn ignore_send(r: Result(Unit, Process.SendError)) : Unit
  case r
    Ok(_): Unit
    Error(_): Unit
  end
end

fn start_counter(procs: Processes) : Pid(CounterMsg)
  Process.spawn[CounterMsg](
    procs,
    fn(inbox)
      var total = 10
      var running = true
      while running
        case inbox.receive(5.seconds)
          Ok(Add(amount: n, reply: r)):
            total += n
            ignore_send(r.send(total))
          Ok(Current(reply: r)): ignore_send(r.send(total))
          Ok(Quit): running = false
          Error(_): running = false
        end
      end
    end
  ) or
    stop "spawn counter"
end

fn bump_twice(procs: Processes, counter: Pid(CounterMsg), n: Int) : Int
  _first = Process.ask[CounterMsg, Int](
    procs,
    counter,
    5.seconds,
    fn(r) Add(amount: n, reply: r) end
  ) or
    stop "add 1"
  Process.ask[CounterMsg, Int](procs, counter, 5.seconds, fn(r) Add(amount: n, reply: r) end) or
    stop "add 2"
end

fn main(io: Console, procs: Processes)
  counter = start_counter(procs)
  total = bump_twice(procs, counter, 6)
  current = Process.ask[CounterMsg, Int](procs, counter, 5.seconds, fn(r) Current(reply: r) end) or
    stop "current"
  ignore_send(counter.send(Quit))
  io.print("total=#{total},current=#{current}")
end
