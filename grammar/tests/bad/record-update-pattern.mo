# error: this can't be matched
module Main

struct User
  age: Int
end

fn bad(u: User) : Int
  case u
    x with { age: 1 }: 1
  end
end
