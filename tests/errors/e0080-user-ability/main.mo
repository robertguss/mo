module Main

ability Summary
  fn summarize(self: Self) : Text
end

struct Item
  x: Int
end

fn show[T](v: T) : Text where T: Summary
  v.summarize
end

fn main()
  _ = show(Item(x: 1))
end
