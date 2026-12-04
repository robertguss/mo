module Main
expose cap

fn cap(n: Int) : Int
  promise
    result <= 10
  end
  examples
    cap(20) == 10
  end

  if n > 10: 10 else: n
end
