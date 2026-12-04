module Tz
expose Tz, ZonedTime(..), LocalResolution(..), named, name, at, resolve_local

struct Tz
  name: Text
end

struct ZonedTime
  utc: Time
  civil: Time
  offset_seconds: Int
  daylight?: Bool
  abbreviation: Text
end

enum LocalResolution
  Unique(Time)
  Ambiguous(earlier: Time, later: Time)
  Skipped(before: Time, after: Time)
end

fn named(name: Text) : Option(Tz)
  epoch = try Time.from_unix_micros(0)
  _offset = try Tz.offset_raw(name, epoch)
  Some(Tz(name: name))
end

fn name(zone: Tz) : Text
  zone.name
end

fn at(zone: Tz, instant: Time) : Option(ZonedTime)
  (offset, daylight?, label) = try Tz.offset_raw(zone.name, instant)
  civil = try instant.checked_add(offset.seconds)
  Some(
    ZonedTime(
      utc: instant,
      civil: civil,
      offset_seconds: offset,
      daylight?: daylight?,
      abbreviation: label
    )
  )
end

fn resolve_local(zone: Tz, civil: Time) : Option(LocalResolution)
  (kind, first_us, second_us) = try Tz.resolve_local_raw(zone.name, civil)
  first = try Time.from_unix_micros(first_us)
  second = try Time.from_unix_micros(second_us)
  case kind
    0: Some(Unique(first))
    1: Some(Ambiguous(earlier: first, later: second))
    2: Some(Skipped(before: first, after: second))
    _: None
  end
end

test "embedded New York rules resolve spring gaps and autumn ambiguity"
  zone = named("America/New_York") or stop "embedded New York"
  assert named("not/a/real/zone") == None
  spring = Time.parse("2026-03-08T02:30:00Z") or stop "spring fixture"
  fall = Time.parse("2026-11-01T01:30:00Z") or stop "fall fixture"
  assert zone.resolve_local(spring) is Some(Skipped(before: before, after: after))
  assert before.to_text == "2026-03-08T06:59:59.999999Z"
  assert after.to_text == "2026-03-08T07:00:00Z"
  assert zone.resolve_local(fall) is Some(Ambiguous(earlier: early, later: late))
  assert early.to_text == "2026-11-01T05:30:00Z"
  assert late.to_text == "2026-11-01T06:30:00Z"
  assert zone.at(early).map(fn(value) value.abbreviation end) == Some("EDT")
  assert zone.at(late).map(fn(value) value.abbreviation end) == Some("EST")
  summer = Time.parse("2100-07-01T00:00:00Z") or stop "future fixture"
  assert zone.at(summer).map(fn(value) value.offset_seconds end) == Some(-14400)
end
