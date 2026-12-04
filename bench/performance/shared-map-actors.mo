module SharedMapActors

actor Counts
  state Map(Int, Int) = {0: 0}.remove(0)
  calls populate, bump
end

fn populate(state: Map(Int, Int), _now: Time) : (Map(Int, Int), Int)
  var values = state
  for i in 0..20_000
    values = values.set(i, i)
  end
  (values, values.size)
end

fn bump(state: Map(Int, Int), _now: Time) : (Map(Int, Int), (Int, Int, Int))
  var values = state
  var checksum = 0
  for i in 0..2_000
    previous = values
    values = values.set(i, i + 1)
    checksum += (previous.get(i) or 0)
  end
  (values, (values.size, checksum, values.get(399) or 0))
end

fn main(console: Console, counts: Counts)
  _size = counts.populate
  (size, checksum, chosen) = counts.bump
  console.print("#{size} #{checksum} #{chosen}")
end
