module Client
expose history
use Ticks{Ticks}

fn history(sim: Ticks) : Result(List((Time, Int)), SimulationError)
  Actor.send(sim, Ticks.history)
end
