module Map
expose update, contains?, merge, merge_with, map_values, filter, filter_map, any?, all?

## Sets the key to f of its value, or of default when it has none.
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
