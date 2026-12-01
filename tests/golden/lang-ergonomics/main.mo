module Main

struct User
  name: Text
  age: Int
end

fn pick(x: Option(Text)) : Text
  value = x or return "none"
  value
end

fn parse_or_fail(x: Result(Int, Text)) : Result(Int, Text)
  value = x or return Error("no number")
  Ok(value * 2)
end

fn total(xs: List(Option(Int))) : Int
  var sum: Int = 0
  for x in xs
    v = x or continue
    if v == 9
      break
    end
    sum += v
  end
  sum
end

fn totalr(xs: List(Result(Int, Text))) : Result(Int, Text)
  var sum: Int = 0
  for x in xs
    v = x or return Error("bad item")
    sum += v
  end
  Ok(sum)
end

fn describe(x: Option(Int)) : Text
  case x
    Some(..): "some"
    None: "none"
  end
end

fn width_of(u: User) : Int
  case u
    User(name: n, ..): n.char_count
  end
end

fn main(console: Console)
  var scores: Map(Text, Int) = {}
  scores = scores.set("a", 1)
  user = User(name: "ana", age: 30)
  aged = user with { age: user.age + 1 }
  renamed = aged with { name: "bea" }
  console.print("#{renamed.name}:#{renamed.age}")
  console.print(pick(None))
  console.print(pick(Some("here")))
  case parse_or_fail(Ok(21))
    Ok(n): console.print("ok=#{n}")
    Error(e): console.print("err=#{e}")
  end
  case parse_or_fail(Error("x"))
    Ok(n): console.print("ok=#{n}")
    Error(e): console.print("err=#{e}")
  end
  console.print(total([Some(1), None, Some(2), Some(9), Some(5)]).to_text)
  case totalr([Ok(1), Ok(2)])
    Ok(n): console.print("sum=#{n}")
    Error(e): console.print(e)
  end
  console.print(describe(Some(4)))
  console.print(describe(None))
  console.print(width_of(user).to_text)
  console.print("score=#{scores.get("a") or 0}")
end
