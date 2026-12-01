# error: .. can only end a case pattern
module Main

fn bad(x: Option(Int)) : Int
  case x
    Some(.., y): y
    None: 0
  end
end
