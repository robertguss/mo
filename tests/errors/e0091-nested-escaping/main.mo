module Main

fn run(console: Console) : List(fn())
  [1, 2].map(fn(x) fn() console.print("#{x}") end end)
end

fn main()
end
