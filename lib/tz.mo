module Tz
expose Tz, ZonedTime(..), LocalResolution(..), named, name, at, resolve_local

struct Tz
  name: Text
end

fn named(name: Text) : Option(Tz)
  epoch = try Time.from_unix_micros(0)
  _zoned = try Tz.at_zone(name, epoch)
  Some(Tz(name: name))
end

fn name(zone: Tz) : Text
  zone.name
end

fn at(zone: Tz, instant: Time) : Option(ZonedTime)
  Tz.at_zone(zone.name, instant)
end

fn resolve_local(zone: Tz, civil: Time) : Option(LocalResolution)
  Tz.resolve_local_zone(zone.name, civil)
end

fn check_zone_round_trip(instant: Time) : Bool
  promise "any instant mapped through UTC or America/New_York resolves back to itself"
    result
  end

  utc = named("UTC") or stop "embedded UTC"
  ny = named("America/New_York") or stop "embedded New York"
  utc_ok = case utc.at(instant)
    None: false
    Some(z): z.offset_seconds == 0 and
      z.utc == instant and
      z.civil == instant and
      utc.resolve_local(z.civil) == Some(Unique(instant))
  end
  ny_ok = case ny.at(instant)
    None: true
    Some(z): z.utc == instant and (
      case ny.resolve_local(z.civil)
        Some(Unique(t)): t == instant
        Some(Ambiguous(earlier: early, later: late)): early == instant or late == instant
        Some(Skipped(before: _, after: _)): false
        None: false
      end
    )
  end
  utc_ok and ny_ok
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
