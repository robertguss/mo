# error: ..rest stands only at the end of a list pattern
module Main

fn f(x: Int) : Int
  x
end

fn bad() : Int
  f(..)
end
