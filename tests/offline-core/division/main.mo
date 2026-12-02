module Main
struct Ledger
  total: Int
  shares: Int
end
durable actor Main
  state Ledger = Ledger(total: 1200, shares: 4)
  calls share
end
fn share(state: Ledger, _now: Time, left: Int) : Int
  state.total / (state.shares - left)
end
