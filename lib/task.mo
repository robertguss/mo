module Task
expose all, both, race, map_bounded

fn all[T](tasks: List(fn() : T)) : List(T)
  var complete = []
  for task in tasks
    complete = complete.append(task())
  end
  complete
end

fn both[A, B](left: fn() : A, right: fn() : B) : (A, B)
  a = left()
  b = right()
  (a, b)
end

fn race[T](tasks: List(fn() : T)) : Option(T)
  case tasks.first
    None: None
    Some(task): Some(task())
  end
end

fn map_bounded[T, U](items: List(T), max_concurrency: Int, work: fn(T) : U) : List(U)
  if max_concurrency < 1 or max_concurrency > 64
    stop "Task.map_bounded requires concurrency from 1 to 64"
  end
  var complete = []
  for item in items
    complete = complete.append(work(item))
  end
  complete
end

test "structured tasks preserve result order in specs"
  assert all([fn() 4 end, fn() 9 end]) == [4, 9]
  assert both(fn() 5 end, fn() "other" end) == (5, "other")
  selected = race([fn() 3 end, fn() 7 end])
  assert selected == Some(3) or selected == Some(7)
  assert race[Int]([]) == None
  assert map_bounded([1, 2, 3], 2, fn(n) n * 2 end) == [2, 4, 6]
end
