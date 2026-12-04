module Main

fn main(console: Console)
  values = [1, 3, 5]
  ordered = {"first": values.first or 0, "last": values.last or 0}
  console.print("#{ordered}")
end
