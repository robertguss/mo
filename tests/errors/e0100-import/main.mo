module Main
use Helpers { snapshot }
durable actor Main
  state Int = 0
  calls snapshot
end
