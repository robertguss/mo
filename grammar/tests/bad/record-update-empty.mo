# error: unexpected }
module Main

struct User
  age: Int
end

fn bad(u: User) : User
  u with {}
end
