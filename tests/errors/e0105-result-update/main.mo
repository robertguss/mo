module Main
use Types{Private, Hidden}
durable actor Main
  state Option(Private) = None
  calls update, snapshot
end
fn update(state: Option(Private), _now: Time) : Result((Option(Private), Bool), Text)
  Ok((state, true))
end
fn snapshot(state: Option(Private), _now: Time) : Result((Option(Private), Bool), Hidden)
  Ok((state, true))
end
