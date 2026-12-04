module Main

fn apply_one[Item](x: Item, visit: fn(Item))
  visit(x)
end

fn apply_pair[Item](a: Item, b: Item, visit: fn(Item))
  apply_one(a, visit)
  apply_one(b, visit)
end

fn main(console: Console)
  mapped = [1, 2].map(fn(n)
    console.print("map #{n}")
    n * 10
  end)
  console.print("#{mapped}")

  sorted = ["ccc", "a", "bb"].sort_by(fn(s)
    console.print("key #{s}")
    s.byte_count
  end)
  console.print("#{sorted}")

  nested = [[10, 20], [30]].map(fn(row)
    row.map(fn(x)
      console.print("nested #{x}")
      x + 1
    end)
  end)
  console.print("#{nested}")

  apply_pair("alpha", "beta", fn(tag) console.print("pair #{tag}") end)
end
