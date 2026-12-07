module Map
expose update, contains?, merge, merge_with, map_values, filter, filter_map, any?, all?

fn update(entries: Map(K, V), key: K, default: V, f: fn(V) : V) : Map(K, V)
  examples
    {"a": 1}.update("a", 0, fn(n) n + 1 end) == {"a": 2}
    {"a": 1}.update("b", 10, fn(n) n + 1 end) == {"a": 1, "b": 11}
  end

  current = entries.get(key) or default
  entries.set(key, f(current))
end

test "take removes and returns a value, or leaves the map unchanged"
  (found, rest) = {"a": 1, "b": 2}.take("a")
  assert found == Some(1)
  assert rest == {"b": 2}
  (missing, same) = {"a": 1}.take("z")
  assert missing == None
  assert same == {"a": 1}
end

test "update uses the existing value or the default once"
  assert {"a": 1}.update("a", 0, fn(n) n + 1 end) == {"a": 2}
  assert {"a": 1}.update("b", 10, fn(n) n + 1 end) == {"a": 1, "b": 11}
end

test "map combinators preserve insertion order and resolve collisions"
  left = {"b": 2, "a": 1}
  right = {"b": 5, "c": 3}
  assert left.contains?("b") and left.has?("b")
  assert left.merge(right).entries == [("b", 5), ("a", 1), ("c", 3)]
  merged = left.merge_with(right, fn(a, b) a + b end)
  assert merged.map_values(fn(n) n * 2 end).entries == [("b", 14), ("a", 2), ("c", 6)]
  assert merged.filter(fn(k, v) k != "a" and v > 3 end) == {"b": 7}
  assert merged.filter_map(fn(k, n) if k == "b": Some(n.to_text) else: None end) == {"b": "7"}
  assert merged.any?(fn(k, n) k == "b" and n == 7 end)
  assert merged.all?(fn(_k, n) n > 0 end)
end

fn contains?(entries: Map(K, V), key: K) : Bool
  entries.has?(key)
end

fn merge(left: Map(K, V), right: Map(K, V)) : Map(K, V)
  var out = left
  for (key, value) in right
    out = out.set(key, value)
  end
  out
end

fn merge_with(left: Map(K, V), right: Map(K, V), resolve: fn(V, V) : V) : Map(K, V)
  var out = left
  for (key, value) in right
    merged = case out.get(key)
      Some(previous): resolve(previous, value)
      None: value
    end
    out = out.set(key, merged)
  end
  out
end

fn map_values(entries: Map(K, V), f: fn(V) : U) : Map(K, U)
  var out = {}
  for (key, value) in entries
    out = out.set(key, f(value))
  end
  out
end

fn filter(entries: Map(K, V), pred: fn(K, V) : Bool) : Map(K, V)
  var out = {}
  for (key, value) in entries
    if pred(key, value)
      out = out.set(key, value)
    end
  end
  out
end

fn filter_map(entries: Map(K, V), f: fn(K, V) : Option(U)) : Map(K, U)
  var out = {}
  for (key, value) in entries
    if f(key, value) is Some(mapped)
      out = out.set(key, mapped)
    end
  end
  out
end

fn any?(entries: Map(K, V), pred: fn(K, V) : Bool) : Bool
  for (key, value) in entries
    return true if pred(key, value)
  end
  false
end

fn all?(entries: Map(K, V), pred: fn(K, V) : Bool) : Bool
  for (key, value) in entries
    return false if not pred(key, value)
  end
  true
end

fn ref_map_set(model: List((Int, Int)), key: Int, value: Int) : List((Int, Int))
  var out = []
  var replaced = false
  for (k, v) in model
    if k == key
      out = out.append((key, value))
      replaced = true
    else
      out = out.append((k, v))
    end
  end
  if not replaced
    out = out.append((key, value))
  end
  out
end

fn ref_map_get(model: List((Int, Int)), key: Int) : Option(Int)
  model.find(fn(e) e.0 == key end).map(fn(e) e.1 end)
end

fn ref_map_remove(model: List((Int, Int)), key: Int) : List((Int, Int))
  model.filter(fn(e) e.0 != key end)
end

test "differential check against association-list model across 200 map operations"
  var entries: Map(Int, Int) = {}
  var other: Map(Int, Int) = {}
  var model: List((Int, Int)) = []
  var other_model: List((Int, Int)) = []
  var seed = 1337
  for step in 0..200
    seed = (seed * 1103515245 + 12345) % 2147483647
    op = seed % 5
    key = (seed / 5) % 29
    val = step - 50
    snapshot = entries
    snapshot_model = model
    if op == 0
      entries = entries.set(key, val)
      model = ref_map_set(model, key, val)
    else if op == 1
      entries = entries.remove(key)
      model = ref_map_remove(model, key)
    else if op == 2
      (got, rest) = entries.take(key)
      assert got == ref_map_get(model, key)
      entries = rest
      model = ref_map_remove(model, key)
    else if op == 3
      entries = entries.update(key, 7, fn(v) v + 3 end)
      prev = ref_map_get(model, key) or 7
      model = ref_map_set(model, key, prev + 3)
    else
      other = other.set(key, val)
      other_model = ref_map_set(other_model, key, val)
      entries = entries.merge_with(other, fn(a, b) a + b end)
      for (ok, ov) in other_model
        merged_val = case ref_map_get(model, ok)
          Some(existing): existing + ov
          None: ov
        end
        model = ref_map_set(model, ok, merged_val)
      end
    end
    assert entries.entries == model
    assert snapshot.entries == snapshot_model
    assert entries.size == model.size
    assert entries.contains?(key) == ref_map_get(model, key).some?
    assert entries.get(key) == ref_map_get(model, key)
    assert entries.filter(fn(_k, v) v >= 0 end).entries == model.filter(fn(e) e.1 >= 0 end)
    assert entries.map_values(fn(v) v * 2 end).entries == model.map(fn(e) (e.0, e.1 * 2) end)
  end
end
