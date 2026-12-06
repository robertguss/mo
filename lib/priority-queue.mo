module PriorityQueue
expose PriorityQueue, new, size, empty?, peek, push, pop

struct PriorityQueue(Item)
  items: List(Item)
end

fn new[Item]() : PriorityQueue(Item)
  PriorityQueue(items: [])
end

fn size[Item](queue: PriorityQueue(Item)) : Int
  queue.items.size
end

fn empty?[Item](queue: PriorityQueue(Item)) : Bool
  queue.items.empty?
end

fn peek[Item](queue: PriorityQueue(Item)) : Option(Item)
  queue.items.first
end

fn push[Item](queue: PriorityQueue(Item), item: Item) : PriorityQueue(Item) where Item: Order
  case queue
    PriorityQueue(items: items):
      index = items.size
      PriorityQueue(items: sift_up(items.append(item), index, item))
  end
end

fn sift_up[Item](items: List(Item), index: Int, item: Item) : List(Item) where Item: Order
  var out = items
  var hole = index
  while hole > 0
    parent = (hole - 1) / 2
    previous = out.get(parent) or stop "priority queue parent index"
    break if previous <= item
    out = out.set(hole, previous) or stop "priority queue insertion index"
    hole = parent
  end
  out.set(hole, item) or stop "priority queue insertion index"
end

fn pop[Item](queue: PriorityQueue(Item)) : (Option(Item), PriorityQueue(Item)) where Item: Order
  case queue
    PriorityQueue(items: items):
      case items.first
        None: (None, PriorityQueue(items: items))
        Some(item):
          (last, rest) = items.pop_last
          if rest.empty?
            (Some(item), PriorityQueue(items: rest))
          else
            moved = last or stop "nonempty priority queue"
            (Some(item), PriorityQueue(items: sift_down(rest, moved)))
          end
      end
  end
end

fn sift_down[Item](items: List(Item), item: Item) : List(Item) where Item: Order
  var out = items
  var hole = 0
  while hole < out.size / 2
    left = 2 * hole + 1
    right = left + 1
    left_value = out.get(left) or stop "priority queue left child index"
    (child, child_value) = case out.get(right)
      Some(right_value): if right_value < left_value: (right, right_value) else: (left, left_value)
      None: (left, left_value)
    end
    break if item <= child_value
    out = out.set(hole, child_value) or stop "priority queue removal index"
    hole = child
  end
  out.set(hole, item) or stop "priority queue removal index"
end

test "priority queue preserves snapshots and drains in sorted order"
  var queue = new()
  var values = []
  var seed = 31
  for _ in 0..300
    seed = (109 * seed + 89) % 1021
    item = seed % 117
    queue = queue.push(item)
    values = values.append(item)
  end
  original = queue
  sorted = values.sort
  assert queue.peek == sorted.first
  for expected in sorted
    (found, rest) = queue.pop
    assert found == Some(expected)
    queue = rest
  end
  assert queue.empty?
  assert queue.pop.0 == None
  assert original.size == values.size
  assert original.peek == sorted.first
end

fn ref_pop_min(model: List(Int)) : (Option(Int), List(Int))
  sorted = model.sort
  case sorted.pop_first
    (None, _): (None, [])
    (Some(smallest), rest): (Some(smallest), rest)
  end
end

test "differential check against sorted-list model across interleaved push and pop"
  var queue = new()
  var model: List(Int) = []
  var seed = 42
  for step in 0..250
    seed = (seed * 1103515245 + 12345) % 2147483647
    op = seed % 5
    snapshot = queue
    snapshot_size = model.size
    if op < 3 or step % 40 == 0
      item = (seed / 5) % 41 - 20
      queue = queue.push(item)
      model = model.append(item)
    else
      (got, rest) = queue.pop
      (want, rest_model) = ref_pop_min(model)
      assert got == want
      queue = rest
      model = rest_model
    end
    assert queue.size == model.size
    assert queue.empty? == model.empty?
    assert queue.peek == model.sort.first
    assert snapshot.size == snapshot_size
  end
  while not model.empty?
    (got, rest) = queue.pop
    (want, rest_model) = ref_pop_min(model)
    assert got == want
    queue = rest
    model = rest_model
  end
  assert queue.empty?
end
