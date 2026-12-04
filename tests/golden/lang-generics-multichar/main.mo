module Main

struct User
  name: Text
end

struct PairEntry(Key, Val)
  key: Key
  val: Val
end

enum Choice(Left, Right)
  PickLeft(Left)
  PickRight(Right)
end

fn make_left[Left, Right](v: Left) : Choice(Left, Right)
  PickLeft(v)
end

fn make_right[Left, Right](v: Right) : Choice(Left, Right)
  PickRight(v)
end

fn lookup_or[Key, Val](items: List(PairEntry(Key, Val)), target: Key, fallback: Val) : Val
  where Key: Equal + Text, Val: Text
  for item in items
    if item.key == target
      return item.val
    end
  end
  fallback
end

fn swap_implicit(b: B, a: A) : (A, B)
  (a, b)
end

fn tag_for_user[Item](item: Item, owner: User) : Text where Item: Text
  "#{owner.name}:#{item}"
end

fn main(console: Console)
  entries = [PairEntry(key: "a", val: 10), PairEntry(key: "b", val: 20)]
  console.print("#{lookup_or[Text, Int](entries, "b", 0)}")
  console.print("#{lookup_or(entries, "z", 99)}")
  console.print("#{make_left[Int, Text](7)}")
  console.print("#{make_right[Int, Text]("right")}")
  console.print("#{swap_implicit[Text, Int]("ok", 42)}")
  alice = User(name: "alice")
  console.print(tag_for_user[Int](5, alice))
end
