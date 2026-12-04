module SharedListSnapshots

fn main(args: Args, console: Console)
  size = (args.list.first or "100000").to_int or 100_000
  var values: List(Int) = []
  for n in 0..size
    values = values.append(n)
  end
  var checksum = 0
  for n in 0..2_000
    snapshot = values
    values = values.set(n % size, n + 7) or []
    checksum += (snapshot.get(n % size) or 0)
  end
  console.print("#{values.size} #{checksum}")
end
