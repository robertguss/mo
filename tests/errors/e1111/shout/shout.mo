module Shout
expose loudly, upper

fn upper(text: Text) : Text
  text.ascii_uppercase
end

fn loudly(console: Console, text: Text)
  console.print(upper(text))
end
