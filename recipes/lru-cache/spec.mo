module Spec
use LruCache

fn witness_signatures(cap: Int, k: Int, v: Text) : (Int, Int, Option(Text), List(Int))
  c0 = LruCache.new[Int, Text](cap)
  c1 = LruCache.put(c0, k, v)
  (got, c2) = LruCache.get(c1, k)
  c3 = LruCache.remove(c2, k)
  (LruCache.size(c3), LruCache.capacity(c3), got, LruCache.keys(c3))
end

fn check_put_get_and_capacity(raw_cap: Int, key: Int, value: Int) : Bool
  promise "put then get returns value when capacity > 0, negative capacities clamp to 0, and size never exceeds capacity"
    result
  end

  cap = if raw_cap > 32: 32 else: raw_cap
  c0 = LruCache.new[Int, Int](cap)
  c1 = LruCache.put(c0, key, value)
  (got, c2) = LruCache.get(c1, key)
  bound_ok = LruCache.capacity(c0) >= 0 and
    LruCache.size(c1) <= LruCache.capacity(c1) and
    LruCache.size(c2) <= LruCache.capacity(c2)
  if cap <= 0
    bound_ok and LruCache.capacity(c0) == 0 and LruCache.size(c1) == 0 and got == None
  else
    bound_ok and LruCache.capacity(c0) == cap and got == Some(value) and LruCache.size(c2) == 1
  end
end

fn ref_put(model: List((Int, Int)), cap: Int, key: Int, val: Int) : List((Int, Int))
  return [] if cap <= 0
  without = model.filter(fn(e) e.0 != key end)
  updated = without.append((key, val))
  if updated.size > cap: updated.drop(1) else: updated
end

fn ref_get(model: List((Int, Int)), key: Int) : (Option(Int), List((Int, Int)))
  case model.find(fn(e) e.0 == key end)
    None: (None, model)
    Some(entry): (Some(entry.1), model.filter(fn(e) e.0 != key end).append(entry))
  end
end

fn ref_remove(model: List((Int, Int)), key: Int) : List((Int, Int))
  model.filter(fn(e) e.0 != key end)
end

test "LRU cache evicts least-recently-used entries and preserves snapshots"
  c0 = LruCache.new[Text, Int](2)
  c1 = LruCache.put(c0, "a", 1)
  c2 = LruCache.put(c1, "b", 2)
  (got_a, c3) = LruCache.get(c2, "a")
  assert got_a == Some(1)
  c4 = LruCache.put(c3, "c", 3)
  assert LruCache.get(c4, "b").0 == None
  assert LruCache.get(c4, "a").0 == Some(1)
  assert LruCache.get(c4, "c").0 == Some(3)
  assert LruCache.size(c2) == 2
  assert LruCache.get(c2, "b").0 == Some(2)
end

test "differential check against linear recency model across 100 steps"
  cap = 5
  var cache = LruCache.new[Int, Int](cap)
  var model: List((Int, Int)) = []
  var seed = 53
  for step in 0..100
    seed = (seed * 1103515245 + 12345) % 2147483647
    op = seed % 4
    key = (seed / 4) % 9
    val = step
    if op == 0 or op == 1
      cache = LruCache.put(cache, key, val)
      model = ref_put(model, cap, key, val)
    else if op == 2
      (got, next_cache) = LruCache.get(cache, key)
      (want, next_model) = ref_get(model, key)
      assert got == want
      cache = next_cache
      model = next_model
    else
      cache = LruCache.remove(cache, key)
      model = ref_remove(model, key)
    end
    assert LruCache.size(cache) == model.size
    assert LruCache.size(cache) <= cap
    assert LruCache.keys(cache).sort == model.map(fn(e) e.0 end).sort
  end
end
