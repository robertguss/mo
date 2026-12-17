module SharedMapActors
use Process

enum CountsMsg
  Populate(reply: Pid(Int))
  Bump(reply: Pid((Int, Int, Int)))
  Quit
end

fn ignore_send[E](r: Result(Unit, E)) : Unit
  case r
    Ok(_): Unit
    Error(_): Unit
  end
end

fn populate(state: Map(Int, Int)) : (Map(Int, Int), Int)
  var values = state
  for i in 0..20_000
    values = values.set(i, i)
  end
  (values, values.size)
end

fn bump(state: Map(Int, Int)) : (Map(Int, Int), (Int, Int, Int))
  var values = state
  var checksum = 0
  for i in 0..2_000
    previous = values
    values = values.set(i, i + 1)
    checksum += (previous.get(i) or 0)
  end
  (values, (values.size, checksum, values.get(399) or 0))
end

fn main(console: Console, procs: Processes)
  counts = Process.spawn[CountsMsg](
    procs,
    fn(inbox)
      var state = {0: 0}.remove(0)
      var running = true
      while running
        case inbox.receive(30.seconds)
          Ok(Populate(reply: r)):
            (next_state, count) = populate(state)
            state = next_state
            ignore_send(r.send(count))
          Ok(Bump(reply: r)):
            (next_state, summary) = bump(state)
            state = next_state
            ignore_send(r.send(summary))
          Ok(Quit): running = false
          Error(_): running = false
        end
      end
    end
  ) or
    stop "spawn counts"
  _size = Process.ask[CountsMsg, Int](procs, counts, 30.seconds, fn(r) Populate(reply: r) end) or
    stop "populate"
  (size, checksum, chosen) = Process.ask[CountsMsg, (Int, Int, Int)](
    procs,
    counts,
    30.seconds,
    fn(r) Bump(reply: r) end
  ) or
    stop "bump"
  ignore_send(counts.send(Quit))
  console.print("#{size} #{checksum} #{chosen}")
end
