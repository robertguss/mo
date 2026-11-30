module Map
expose update

## Sets the key to f of its value, or of default when it has none.
fn update(entries: Map(K, V), key: K, default: V, f: fn(V) : V) : Map(K, V)
  examples
    {"a": 1}.update("a", 0, fn(n) n + 1 end) == {"a": 2}
    {"a": 1}.update("b", 10, fn(n) n + 1 end) == {"a": 1, "b": 11}
  end

  (existing, rest) = entries.take(key)
  rest.set(key, f(existing or default))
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
