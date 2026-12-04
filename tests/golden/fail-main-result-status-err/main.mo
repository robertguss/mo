module Main

fn main(console: Console) : Result(Int, Text)
  console.print("before error")
  Error("status failure")
end
