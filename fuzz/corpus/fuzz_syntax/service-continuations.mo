durable actor Main
  state List(Int) = # initializer
    [1, 2]
  calls state, # comma
    tools, every, token, from, env
  every 1. # duration
    minute env # handler
end # close
