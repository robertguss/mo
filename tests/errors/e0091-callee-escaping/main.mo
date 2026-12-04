module Main

fn keep(f: fn()) : fn()
  f
end

fn run(console: Console) : fn()
  keep(fn() console.print("escaped") end)
end

fn main()
end
