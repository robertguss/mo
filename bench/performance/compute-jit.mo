module ComputeJit

fn fib(n: Int) : Int
  if n < 2: n else: fib(n - 1) + fib(n - 2)
end

fn bench_fib_recursive() : Int
  fib(27)
end

fn bench_prime_sieve() : Int
  var composite = Set.empty[Int]
  var count = 0
  for prime in 2..20_000
    if not composite.contains?(prime)
      count += 1
      var multiple = prime * prime
      while multiple < 20_000
        composite = composite.add(multiple)
        multiple += prime
      end
    end
  end
  count
end

fn bench_float_kernel() : Float
  var x = 0.625
  var sum = 0.0
  for _ in 0..500_000
    x = 3.875 * x * (1.0 - x)
    sum += x
  end
  sum
end

enum Phase
  Read
  Write
  Flush
end

struct State
  phase: Phase
  read: Int
  written: Int
end

fn bench_state_machine() : Int
  var state = State(phase: Read, read: 0, written: 0)
  for i in 0..100_000
    state = case state.phase
      Read: State(phase: Write, read: state.read + i, written: state.written)
      Write: State(phase: Flush, read: state.read, written: state.written + state.read % 17)
      Flush: State(phase: Read, read: state.read, written: state.written + 1)
    end
  end
  state.read + state.written
end
