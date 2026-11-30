module Main

fn call_a() : Int
  a()
end

fn read_b() : Int
  b
end

a = fn() read_b() end
b = call_a()
fn main() : Int
  a() + b
end
