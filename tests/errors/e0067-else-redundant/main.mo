module Main

fn pick(flag?: Bool) : Int
  case flag?
    true: 1
    false: 0
    else: 2
  end
end

fn main()
end
