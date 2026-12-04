module Main

enum Color
  Red
  Green
  Blue
  Custom(Text)
end

fn describe_number(n: Int) : Text
  case n
    0: "zero"
    1 | 2: "small"
    else: "other:#{n}"
  end
end

fn describe_color(c: Color) : Text
  case c
    Red: "red"
    else:
      tag = "fallback"
      "#{tag}:#{c}"
  end
end

fn main(console: Console)
  console.print(describe_number(0))
  console.print(describe_number(2))
  console.print(describe_number(15))
  console.print(describe_color(Red))
  console.print(describe_color(Blue))
  console.print(describe_color(Custom("gold")))
end
