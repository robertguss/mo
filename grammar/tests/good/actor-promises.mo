## Actor promises follow token; on names a call and stays an ordinary name elsewhere.
durable actor Counter
  state Int = 0
  calls add

  promise
    after >= before
  end

  promise on add  # call promise
    reply implies after == before + on
  end
end

on = 1

fn on(on: Int) : Int
  promise "on is a name" on on
    result == on
  end

  on
end
