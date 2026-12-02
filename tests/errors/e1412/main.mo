module Main

durable actor Main
  state Int = 0
  calls add
end

fn add(state: Int, _now: Time) : (Int, Bool)
  (state + 1, true)
end

fn double(text: Text) : Text
  "#{text}#{text}"
end
