module BTreeMap
expose BTreeMap,
new,
empty?,
get,
set,
remove,
contains?,
first,
last,
pop_first,
pop_last,
range,
keys,
values,
entries,
equals?,
to_text,
to_json,
from_json
use Json

struct BTreeMap(K, V)
  root: Option(Node(K, V))
end

struct Node(K, V)
  key: K
  value: V
  level: Int
  left: Option(Node(K, V))
  right: Option(Node(K, V))
end

fn new() : BTreeMap(K, V)
  BTreeMap(root: None)
end

fn empty?(map: BTreeMap(K, V)) : Bool
  map.root.none?
end

fn get(map: BTreeMap(K, V), key: K) : Option(V) where K: Order
  lookup(map.root, key)
end

fn lookup(tree: Option(Node(K, V)), key: K) : Option(V) where K: Order
  node = try tree
  case key.compare(node.key)
    Less: lookup(node.left, key)
    Equal: Some(node.value)
    Greater: lookup(node.right, key)
  end
end

fn contains?(map: BTreeMap(K, V), key: K) : Bool where K: Order
  get(map, key).some?
end

fn level(node: Option(Node(K, V))) : Int
  case node
    Some(found): found.level
    None: 0
  end
end

fn skew(node: Node(K, V)) : Node(K, V)
  return node if level(node.left) != node.level
  var top = node.left or stop "AA tree left rotation input"
  var lower = node
  lower.left = top.right
  top.right = Some(lower)
  top
end

fn split(node: Node(K, V)) : Node(K, V)
  return node if node.right.none?
  var top = node.right or stop "AA tree right rotation input"
  return node if level(top.right) != node.level
  var lower = node
  lower.right = top.left
  top.left = Some(lower)
  top.level += 1
  top
end

fn set(map: BTreeMap(K, V), key: K, value: V) : BTreeMap(K, V) where K: Order
  BTreeMap(root: Some(insert(map.root, key, value)))
end

fn insert(tree: Option(Node(K, V)), key: K, value: V) : Node(K, V) where K: Order
  var node = tree or Node(key: key, value: value, level: 1, left: None, right: None)
  case key.compare(node.key)
    Less:
      child = node.left
      node.left = None
      node.left = Some(insert(child, key, value))
    Equal: node.value = value
    Greater:
      child = node.right
      node.right = None
      node.right = Some(insert(child, key, value))
  end
  split(skew(node))
end

fn remove(map: BTreeMap(K, V), key: K) : BTreeMap(K, V) where K: Order
  BTreeMap(root: delete_node(map.root, key))
end

fn delete_node(tree: Option(Node(K, V)), key: K) : Option(Node(K, V)) where K: Order
  var node = try tree
  case key.compare(node.key)
    Less:
      child = node.left
      node.left = None
      node.left = delete_node(child, key)
    Greater:
      child = node.right
      node.right = None
      node.right = delete_node(child, key)
    Equal:
      return node.right if node.left.none?
      child = node.left or stop "AA tree predecessor"
      node.left = None
      (previous, remaining) = extract_last(child)
      node.key = previous.0
      node.value = previous.1
      node.left = remaining
  end
  Some(rebalance(node))
end

fn rebalance(old: Node(K, V)) : Node(K, V)
  var node = old
  l = level(node.left)
  r = level(node.right)
  expected = 1 + l.min(r)
  return node if expected >= node.level
  node.level = expected
  if r > expected
    var right = node.right or stop "AA tree right level"
    right.level = expected
    node.right = Some(right)
  end
  node = skew(node)
  if node.right.some?
    var right = skew(node.right or stop "AA tree right child")
    right.right = right.right.map(skew)
    node.right = Some(right)
  end
  node = split(node)
  node.right = node.right.map(split)
  node
end

fn first(map: BTreeMap(K, V)) : Option((K, V))
  first_node(map.root)
end

fn first_node(tree: Option(Node(K, V))) : Option((K, V))
  node = try tree
  if node.left.none?: Some((node.key, node.value)) else: first_node(node.left)
end

fn last(map: BTreeMap(K, V)) : Option((K, V))
  last_node(map.root)
end

fn last_node(tree: Option(Node(K, V))) : Option((K, V))
  node = try tree
  if node.right.none?: Some((node.key, node.value)) else: last_node(node.right)
end

fn extract_first(old: Node(K, V)) : ((K, V), Option(Node(K, V)))
  var node = old
  return ((node.key, node.value), node.right) if node.left.none?
  left = node.left or stop "AA tree first child"
  node.left = None
  (item, rest) = extract_first(left)
  node.left = rest
  (item, Some(rebalance(node)))
end

fn extract_last(old: Node(K, V)) : ((K, V), Option(Node(K, V)))
  var node = old
  return ((node.key, node.value), node.left) if node.right.none?
  right = node.right or stop "AA tree last child"
  node.right = None
  (item, rest) = extract_last(right)
  node.right = rest
  (item, Some(rebalance(node)))
end

fn pop_first(map: BTreeMap(K, V)) : (Option((K, V)), BTreeMap(K, V))
  case map.root
    None: (None, new())
    Some(root):
      (item, rest) = extract_first(root)
      (Some(item), BTreeMap(root: rest))
  end
end

fn pop_last(map: BTreeMap(K, V)) : (Option((K, V)), BTreeMap(K, V))
  case map.root
    None: (None, new())
    Some(root):
      (item, rest) = extract_last(root)
      (Some(item), BTreeMap(root: rest))
  end
end

fn range(map: BTreeMap(K, V), from: K, to: K) : List((K, V)) where K: Order
  if from < to: collect_range(map.root, from, to, []) else: []
end

fn collect_range(tree: Option(Node(K, V)), from: K, to: K, out: List((K, V))) : List((K, V))
  where K: Order
  case tree
    None: out
    Some(node):
      return collect_range(node.right, from, to, out) if node.key < from
      return collect_range(node.left, from, to, out) if node.key >= to
      before = collect_range(node.left, from, to, out)
      collect_range(node.right, from, to, before.append((node.key, node.value)))
  end
end

fn entries(map: BTreeMap(K, V)) : List((K, V))
  collect(map.root, [])
end

fn collect(tree: Option(Node(K, V)), out: List((K, V))) : List((K, V))
  case tree
    None: out
    Some(node):
      before = collect(node.left, out)
      collect(node.right, before.append((node.key, node.value)))
  end
end

fn keys(map: BTreeMap(K, V)) : List(K)
  entries(map).map(fn(entry) entry.0 end)
end

fn values(map: BTreeMap(K, V)) : List(V)
  entries(map).map(fn(entry) entry.1 end)
end

fn equals?(left: BTreeMap(K, V), right: BTreeMap(K, V)) : Bool where K: Equal, V: Equal
  entries(left) == entries(right)
end

fn to_text(map: BTreeMap(K, V)) : Text where K: Text, V: Text
  entries(map).to_text
end

fn to_json(map: BTreeMap(K, V)) : Json where K: Json, V: Json
  entries(map).to_json
end

fn from_json[K, V](value: Json) : Result(BTreeMap(K, V), Text) where K: Order + Json, V: Json
  case Json.from_json[List((K, V))](value)
    Error(error): Error(error.to_text)
    Ok(pairs):
      var map = new()
      for (key, item) in pairs
        map = map.set(key, item)
      end
      Ok(map)
  end
end

fn valid?(tree: Option(Node(Int, Int))) : Bool
  case tree
    None: true
    Some(node):
      n = node.level
      n == level(node.left) + 1 and (level(node.right) == n or level(node.right) == n - 1) and (
        case node.right
          None: true
          Some(right): right.key > node.key and level(right.right) < n
        end
      ) and (
        case node.left
          None: true
          Some(left): left.key < node.key
        end
      ) and
        valid?(node.left) and
        valid?(node.right)
  end
end

test "AA tree remains balanced through shuffled insertions, removals, and end pops"
  var map = new()
  for i in 0..127
    key = (i * 53) % 127
    map = map.set(key, -key)
    assert valid?(map.root)
  end
  original = map
  assert map.keys == (0..127).to_list
  assert map.first == Some((0, 0))
  assert map.last == Some((126, -126))
  assert map.range(10, 13) == [(10, -10), (11, -11), (12, -12)]
  assert map.range(13, 10) == []
  assert map.set(6, 9).get(6) == Some(9)
  assert map.get(6) == Some(-6)
  for i in 0..127
    key = (i * 47) % 127
    assert map.contains?(key)
    map = map.remove(key)
    assert not map.contains?(key)
    assert valid?(map.root)
  end
  assert map.empty?
  assert original.keys == (0..127).to_list

  var ends = original
  for i in 0..63
    (small, tail) = ends.pop_first
    (large, middle) = tail.pop_last
    assert small == Some((i, -i))
    assert large == Some((126 - i, i - 126))
    assert valid?(middle.root)
    ends = middle
  end
  assert ends.entries == [(63, -63)]
end

test "ordered map JSON round trips independent of insertion order"
  map = new().set(3, "c").set(1, "a")
  reversed = new().set(1, "a").set(3, "c")
  assert map.equals?(reversed)
  assert map.to_text == "[(1, \"a\"), (3, \"c\")]"
  case from_json[Int, Text](map.to_json)
    Ok(decoded): assert decoded.equals?(map)
    Error(err): stop err
  end
end

fn ref_set(model: List((Int, Int)), key: Int, value: Int) : List((Int, Int))
  var out = []
  var inserted = false
  for (k, v) in model
    if k == key
      out = out.append((key, value))
      inserted = true
    else if not inserted and key < k
      out = out.append((key, value)).append((k, v))
      inserted = true
    else
      out = out.append((k, v))
    end
  end
  if not inserted
    out = out.append((key, value))
  end
  out
end

fn ref_remove(model: List((Int, Int)), key: Int) : List((Int, Int))
  model.filter(fn(entry) entry.0 != key end)
end

fn ref_get(model: List((Int, Int)), key: Int) : Option(Int)
  model.find(fn(entry) entry.0 == key end).map(fn(entry) entry.1 end)
end

test "differential check against sorted-list reference model across 250 steps"
  var map = new()
  var model: List((Int, Int)) = []
  var seed = 17
  for step in 0..250
    seed = (seed * 1103515245 + 12345) % 2147483647
    op = seed % 5
    key = (seed / 5) % 37
    val = step - 100
    snapshot = map
    snapshot_model = model
    if op == 0 or op == 1
      map = map.set(key, val)
      model = ref_set(model, key, val)
    else if op == 2
      map = map.remove(key)
      model = ref_remove(model, key)
    else if op == 3
      (got, rest) = map.pop_first
      (want, rest_model) = model.pop_first
      assert got == want
      map = rest
      model = rest_model
    else
      (got, rest) = map.pop_last
      (want, rest_model) = model.pop_last
      assert got == want
      map = rest
      model = rest_model
    end
    assert valid?(map.root)
    assert map.entries == model
    assert map.keys == model.map(fn(e) e.0 end)
    assert map.empty? == model.empty?
    assert map.contains?(key) == ref_get(model, key).some?
    assert map.first == model.first
    assert map.last == model.last
    assert map.get(key) == ref_get(model, key)
    lo = key
    hi = key + 9
    assert map.range(lo, hi) == model.filter(fn(e) e.0 >= lo and e.0 < hi end)
    assert snapshot.entries == snapshot_model
  end
end
