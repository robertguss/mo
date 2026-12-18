module List
expose map,
filter,
filter_map,
flat_map,
reduce,
find,
any?,
all?,
count,
sort_by,
sort_by_desc,
sort,
min,
max,
group_by,
try_map,
partition,
find_index,
find_map,
take_while,
drop_while,
slice,
chunks,
windows,
pop_first,
pop_last

fn map(items: List(T), f: fn(T) : U) : List(U)
  examples
    [1, 2, 3].map(fn(n) n * 2 end) == [2, 4, 6]
    ["a", "bc"].map(fn(t) t.byte_count end) == [1, 2]
    [1].drop(1).map(fn(n) n + 1 end) == []
  end

  var mapped = []
  for item in items
    mapped = mapped.append(f(item))
  end
  mapped
end

fn filter(items: List(T), pred: fn(T) : Bool) : List(T)
  examples
    [1, 2, 3, 4].filter(fn(n) n % 2 == 0 end) == [2, 4]
    [1].drop(1).filter(fn(n) n > 0 end) == []
  end

  var kept = []
  for item in items
    if pred(item)
      kept = kept.append(item)
    end
  end
  kept
end

fn filter_map(items: List(T), f: fn(T) : Option(U)) : List(U)
  examples
    ["1", "x", "3"].filter_map(fn(t) t.to_int end) == [1, 3]
  end

  var kept = []
  for item in items
    case f(item)
      Some(value): kept = kept.append(value)
      None: Unit
    end
  end
  kept
end

fn flat_map(items: List(T), f: fn(T) : List(U)) : List(U)
  examples
    [1, 2].flat_map(fn(n) [n, n * 10] end) == [1, 10, 2, 20]
  end

  var joined = []
  for item in items
    joined = joined.concat(f(item))
  end
  joined
end

fn reduce(items: List(T), start: A, f: fn(A, T) : A) : A
  examples
    [1, 2, 3].reduce(0, fn(sum, n) sum + n end) == 6
    ["a", "b"].reduce("", fn(text, t) "#{text}#{t}" end) == "ab"
  end

  var total = start
  for item in items
    total = f(total, item)
  end
  total
end

fn any?(items: List(T), pred: fn(T) : Bool) : Bool
  examples
    [1, 2, 3].any?(fn(n) n > 2 end)
    not [1, 2].any?(fn(n) n > 2 end)
    not [1].drop(1).any?(fn(_n) true end)
  end

  for item in items
    return true if pred(item)
  end
  false
end

fn sort_by(items: List(T), key: fn(T) : K) : List(T) where K: Order
  examples
    ["ccc", "a", "bb"].sort_by(fn(t) t.byte_count end) == ["a", "bb", "ccc"]
    [(1, "b"), (0, "z"), (1, "a")].sort_by(fn(p) p.0 end) == [(0, "z"), (1, "b"), (1, "a")]
  end

  keyed = items.map(fn(item) (key(item), item) end)
  sorted = sort_keyed(keyed)
  sorted.map(fn(pair) pair.1 end)
end

fn sort(items: List(T)) : List(T) where T: Order
  examples
    [3, 1, 2].sort == [1, 2, 3]
    ["b", "a"].sort == ["a", "b"]
    [1].drop(1).sort == []
    [2.0, 1.0].sort == [1.0, 2.0]
  end

  promise "sort preserves length and orders adjacent elements non-decreasingly"
    result.size == items.size and (
      result.size < 2 or
        result.windows(2).all?(fn(w)
          case (w.first, w.last)
            (Some(a), Some(b)): b.compare(a) != Less
            _: false
          end
        end)
    )
  end

  keyed = items.map(fn(item) (item, item) end)
  sorted = sort_keyed(keyed)
  sorted.map(fn(pair) pair.1 end)
end

fn sort_keyed(pairs: List((K, T))) : List((K, T)) where K: Order
  size = pairs.size
  if size < 2
    pairs
  else
    half = size / 2
    merge_keyed(sort_keyed(pairs.take(half)), sort_keyed(pairs.drop(half)))
  end
end

fn merge_keyed(left: List((K, T)), right: List((K, T))) : List((K, T)) where K: Order
  var merged = []
  var i = 0
  var j = 0
  while i < left.size and j < right.size
    case (left.get(i), right.get(j))
      (Some(a), Some(b)):
        if b.0.compare(a.0) == Less
          merged = merged.append(b)
          j += 1
        else
          merged = merged.append(a)
          i += 1
        end
      _: Unit
    end
  end
  merged.concat(left.drop(i)).concat(right.drop(j))
end

fn min(items: List(T)) : Option(T) where T: Order
  examples
    [3, 1, 2].min == Some(1)
    [1].drop(1).min == None
    [(1, "a"), (1, "b")].min == Some((1, "a"))
  end

  promise "min is None iff empty and never greater than any element"
    case result
      None: items.empty?
      Some(m): not items.empty? and items.all?(fn(x) x.compare(m) != Less end)
    end
  end

  var best = None
  for item in items
    case best
      Some(current):
        if item.compare(current) == Less
          best = Some(item)
        end
      None: best = Some(item)
    end
  end
  best
end

fn group_by(items: List(T), key: fn(T) : K) : Map(K, List(T))
  examples
    [1, 2, 3, 4].group_by(fn(n) n % 2 end) == {1: [1, 3], 0: [2, 4]}
    [1].drop(1).group_by(fn(n) n % 2 end) == {}
  end

  var groups = {}
  for item in items
    k = key(item)
    case groups.get(k)
      Some(members):
        groups = groups.set(k, [])
        groups = groups.set(k, members.append(item))
      None: groups = groups.set(k, [item])
    end
  end
  groups
end

fn find(items: List(T), pred: fn(T) : Bool) : Option(T)
  examples
    [1, 2, 3].find(fn(n) n > 1 end) == Some(2)
    [1, 2, 3].find(fn(n) n > 5 end) == None
  end

  for item in items
    return Some(item) if pred(item)
  end
  None
end

fn all?(items: List(T), pred: fn(T) : Bool) : Bool
  examples
    [2, 4].all?(fn(n) n % 2 == 0 end)
    not [2, 3].all?(fn(n) n % 2 == 0 end)
    [1].drop(1).all?(fn(n) n > 100 end)
  end

  for item in items
    return false if not pred(item)
  end
  true
end

fn count(items: List(T), pred: fn(T) : Bool) : Int
  examples
    [1, 2, 3, 4].count(fn(n) n % 2 == 0 end) == 2
    [1].drop(1).count(fn(n) n > 0 end) == 0
  end

  var total = 0
  for item in items
    if pred(item)
      total += 1
    end
  end
  total
end

fn sort_by_desc(items: List(T), key: fn(T) : K) : List(T) where K: Order
  examples
    ["a", "ccc", "bb"].sort_by_desc(fn(t) t.byte_count end) == ["ccc", "bb", "a"]
    [(1, "b"), (2, "z"), (1, "a")].sort_by_desc(fn(p) p.0 end) == [(2, "z"), (1, "b"), (1, "a")]
    [3, 4, 1, 2].sort_by_desc(fn(n) n end) == [4, 3, 2, 1]
  end

  keyed = items.map(fn(item) (key(item), item) end)
  sorted = sort_keyed_desc(keyed)
  sorted.map(fn(pair) pair.1 end)
end

fn sort_keyed_desc(pairs: List((K, T))) : List((K, T)) where K: Order
  size = pairs.size
  if size < 2
    pairs
  else
    half = size / 2
    merge_keyed_desc(sort_keyed_desc(pairs.take(half)), sort_keyed_desc(pairs.drop(half)))
  end
end

fn merge_keyed_desc(left: List((K, T)), right: List((K, T))) : List((K, T)) where K: Order
  var merged = []
  var i = 0
  var j = 0
  while i < left.size and j < right.size
    case (left.get(i), right.get(j))
      (Some(a), Some(b)):
        if b.0.compare(a.0) == Greater
          merged = merged.append(b)
          j += 1
        else
          merged = merged.append(a)
          i += 1
        end
      _: Unit
    end
  end
  merged.concat(left.drop(i)).concat(right.drop(j))
end

fn max(items: List(T)) : Option(T) where T: Order
  examples
    [3, 1, 2].max == Some(3)
    [1].drop(1).max == None
    [(1, "a"), (0, "b")].max == Some((1, "a"))
  end

  promise "max is None iff empty and never less than any element"
    case result
      None: items.empty?
      Some(m): not items.empty? and items.all?(fn(x) m.compare(x) != Less end)
    end
  end

  var best = None
  for item in items
    case best
      Some(current):
        if item.compare(current) == Greater
          best = Some(item)
        end
      None: best = Some(item)
    end
  end
  best
end

test "sort_by keeps the order of equal keys"
  words = ["bb", "a", "cc", "d", "ee"]
  assert words.sort_by(fn(w) w.byte_count end) == ["a", "d", "bb", "cc", "ee"]
end

test "sort puts not-a-number last"
  assert "nan".to_float is Some(not_a_number)
  sorted = [not_a_number, 2.0, 1.0].sort
  assert sorted.take(2) == [1.0, 2.0]
  assert sorted.last is Some(biggest)
  assert biggest != biggest
end

test "sort handles a long list"
  numbers = (0..500).to_list.map(fn(i) (i * 37) % 101 end)
  sorted = numbers.sort
  assert sorted.size == 500
  assert sorted.first == Some(0)
  assert sorted.last == Some(100)
  assert sorted == sorted.sort
  assert sorted.reverse.sort == sorted
end

test "list selection and splitting preserve order and stop at the first failure"
  items = [2, 4, 1, 6, 8]
  even = fn(n) n % 2 == 0 end
  assert items.partition(even) == ([2, 4, 6, 8], [1])
  assert items.find_index(even) == Some(0)
  assert items.find_index(fn(n) n == 6 end) == Some(3)
  assert items.find_index(fn(n) n < 0 end) == None
  assert items.find_map(fn(n) if n > 4: Some(n.to_text) else: None end) == Some("6")
  assert items.take_while(even) == [2, 4]
  assert items.drop_while(even) == [1, 6, 8]
  assert items.slice(-1, 2) == [2, 4]
  assert items.slice(0, 1) == [2]
  assert items.slice(3, 99) == [6, 8]
  assert items.slice(3, 1) == []
  assert items.chunks(2) == [[2, 4], [1, 6], [8]]
  assert items.chunks(1) == [[2], [4], [1], [6], [8]]
  assert items.chunks(0) == []
  assert items.chunks(99) == [items]
  assert items.windows(3) == [[2, 4, 1], [4, 1, 6], [1, 6, 8]]
  assert items.windows(0) == []
  assert items.windows(1) == [[2], [4], [1], [6], [8]]
  assert items.windows(5) == [items]
  assert items.windows(6) == []
  assert items.pop_first == (Some(2), [4, 1, 6, 8])
  assert items.pop_last == (Some(8), [2, 4, 1, 6])
  assert items.take(0).pop_first == (None, [])
  assert items.take(0).pop_last == (None, [])
  assert items.try_map(fn(n) if even(n): Ok(n * 2) else: Error(n) end) == Error(1)
end

fn try_map(items: List(T), f: fn(T) : Result(U, E)) : Result(List(U), E)
  var out = []
  for item in items
    out = out.append(try f(item))
  end
  Ok(out)
end

fn partition(items: List(T), pred: fn(T) : Bool) : (List(T), List(T))
  var passed = []
  var rejected = []
  for item in items
    if pred(item)
      passed = passed.append(item)
    else
      rejected = rejected.append(item)
    end
  end
  (passed, rejected)
end

fn find_index(items: List(T), pred: fn(T) : Bool) : Option(Int)
  var index = 0
  for item in items
    return Some(index) if pred(item)
    index += 1
  end
  None
end

fn find_map(items: List(T), f: fn(T) : Option(U)) : Option(U)
  for item in items
    if f(item) is Some(found)
      return Some(found)
    end
  end
  None
end

fn prefix_length(items: List(T), pred: fn(T) : Bool) : Int
  var count = 0
  for item in items
    break if not pred(item)
    count += 1
  end
  count
end

fn take_while(items: List(T), pred: fn(T) : Bool) : List(T)
  count = prefix_length(items, pred)
  items.take(count)
end

fn drop_while(items: List(T), pred: fn(T) : Bool) : List(T)
  count = prefix_length(items, pred)
  items.drop(count)
end

fn slice(items: List(T), start: Int, end_at: Int) : List(T)
  promise "slice length matches clamped bounds"
    result.size == end_at.min(items.size).max(start.max(0)) - start.max(0)
  end

  from = start.max(0)
  to = end_at.min(items.size).max(from)
  var out = []
  for index in from..to
    case items.get(index)
      Some(item): out = out.append(item)
      None: stop "list slice index"
    end
  end
  out
end

fn chunks(items: List(T), width: Int) : List(List(T))
  promise "chunks respects width bounds and preserves total item count"
    if width < 1: result.empty? else: result.all?(fn(c) c.size >= 1 and c.size <= width end) and
      result.reduce(0, fn(acc, c) acc + c.size end) == items.size
  end

  return [] if width < 1
  step = width.min(items.size)
  var out = []
  var start = 0
  while start < items.size
    end_at = (start + step).min(items.size)
    out = out.append(slice(items, start, end_at))
    start = end_at
  end
  out
end

fn windows(items: List(T), width: Int) : List(List(T))
  promise "windows returns exact window count and width"
    if width < 1 or width > items.size: result.empty? else: result.size == items.size - width + 1 and
      result.all?(fn(w) w.size == width end)
  end

  return [] if width < 1 or width > items.size
  var out = []
  for start in 0..(items.size - width + 1)
    out = out.append(slice(items, start, start + width))
  end
  out
end

fn pop_first(items: List(T)) : (Option(T), List(T))
  case items.first
    Some(item): (Some(item), items.drop(1))
    None: (None, items)
  end
end

fn pop_last(items: List(T)) : (Option(T), List(T))
  case items.last
    Some(item): (Some(item), items.take(items.size - 1))
    None: (None, items)
  end
end

test "List operations match naive reference models across seeded random lists"
  var state = 1337
  for trial in 0..40
    len = trial % 25
    var xs: List(Int) = []
    var k = 0
    while k < len
      state = (state.wrapping_mul(1103515245).wrapping_add(12345)) % 2147483647
      v = (state % 19) - 9
      xs = xs.append(v)
      k += 1
    end
    var ref_sorted: List(Int) = []
    for x in xs
      var inserted = false
      var next_ref: List(Int) = []
      for y in ref_sorted
        if not inserted and x < y
          next_ref = next_ref.append(x)
          inserted = true
        end
        next_ref = next_ref.append(y)
      end
      if not inserted
        next_ref = next_ref.append(x)
      end
      ref_sorted = next_ref
    end
    assert xs.sort == ref_sorted
    assert xs.sort_by_desc(fn(n) n end) == ref_sorted.reverse
    assert xs.min == ref_sorted.first
    assert xs.max == ref_sorted.last

    var indexed: List((Int, Int)) = []
    var idx = 0
    for x in xs
      indexed = indexed.append((x, idx))
      idx += 1
    end
    stable = indexed.sort_by(fn(p) p.0 end)
    var s_idx = 1
    while s_idx < stable.size
      prev = stable.get(s_idx - 1) or stop "prev"
      curr = stable.get(s_idx) or stop "curr"
      assert prev.0 < curr.0 or (prev.0 == curr.0 and prev.1 < curr.1)
      s_idx += 1
    end

    pred = fn(n) n >= 0 end
    (yes, no) = xs.partition(pred)
    assert yes == xs.filter(pred)
    assert no == xs.filter(fn(n) not pred(n) end)
    assert xs.take_while(pred).concat(xs.drop_while(pred)) == xs

    w = (trial % 5) + 1
    assert xs.chunks(w).flat_map(fn(c) c end) == xs
    wins = xs.windows(w)
    expected_wins = if len < w: 0 else: len - w + 1
    assert wins.size == expected_wins
    assert wins.all?(fn(win) win.size == w end)

    s_from = (trial % 7) - 2
    s_to = s_from + (trial % 9)
    c_from = s_from.max(0)
    c_to = s_to.min(xs.size).max(c_from)
    var ref_slice: List(Int) = []
    for si in c_from..c_to
      if xs.get(si) is Some(sv)
        ref_slice = ref_slice.append(sv)
      end
    end
    assert xs.slice(s_from, s_to) == ref_slice

    grouped = xs.group_by(fn(n) n % 3 end)
    var total_grouped = 0
    for (_, members) in grouped.entries
      total_grouped += members.size
    end
    assert total_grouped == xs.size

    (hd, tl) = xs.pop_first
    assert hd == xs.first
    if xs.empty?
      assert tl.empty?
    else
      assert [hd or 0].concat(tl) == xs
    end
    (last_item, init) = xs.pop_last
    assert last_item == xs.last
    if xs.empty?
      assert init.empty?
    else
      assert init.append(last_item or 0) == xs
    end
  end
end
