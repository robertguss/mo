module Main

durable actor Main
  state List(Int) = []
  calls add
end

fn add(state: List(Int), _now: Time) : (List(Int), Bool)
  (state.append(1), true)
end

fn size(items: List(T)) : Int
  items.size
end
