module Main

struct User
  name: Text
  age: Int
end

fn pick(x: Option(Text)) : Text
  value = x or return "none"
  value
end

fn pickr(x: Result(Text, Text)) : Result(Text, Text)
  value = x or return Error("bad")
  Ok(value)
end

fn walk(xs: List(Option(Int))) : Int
  var total: Int = 0
  var empty: List(Int) = []
  for x in xs
    v = x or continue
    if v == 0
      break
    end
    total += v
  end
  total + empty.size
end

fn bump(u: User) : User
  u with { age: u.age + 1, name: u.name }
end

fn describe(x: Option(Int)) : Text
  case x
    Some(..): "some"
    None: "none"
  end
end

fn pair(r: Result(Int, Text)) : Text
  case r
    Ok(..): "ok"
    Error(..): "err"
  end
end

fn named(u: User) : Int
  case u
    User(name: _, ..): 1
  end
end
