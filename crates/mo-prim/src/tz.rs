use mo_bytecode::types::TypeTable;
use mo_def::PrimId;
use mo_def::limits::{MO_TIME_MAX_US, MO_TIME_MIN_US};
use mo_heap::print::format_time;
use mo_heap::{Heap, Value};

use crate::{PrimError, make_record, number::days_from_civil};

#[derive(Clone, Copy)]
struct Offset<'a> {
    seconds: i32,
    dst: bool,
    abbreviation: &'a str,
}

struct Zone<'a> {
    times: &'a [u8],
    indices: &'a [u8],
    types: &'a [u8],
    abbreviations: &'a [u8],
    future: Option<Posix<'a>>,
}

struct Header {
    utc: usize,
    standard: usize,
    leap: usize,
    transitions: usize,
    types: usize,
    chars: usize,
}

impl Header {
    fn read(data: &[u8]) -> Option<Self> {
        if data.get(..4)? != b"TZif" {
            return None;
        }
        let count = |at| Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?) as usize);
        Some(Self {
            utc: count(20)?,
            standard: count(24)?,
            leap: count(28)?,
            transitions: count(32)?,
            types: count(36)?,
            chars: count(40)?,
        })
    }

    fn data_len(&self, time: usize) -> Option<usize> {
        self.transitions
            .checked_mul(time + 1)?
            .checked_add(self.types.checked_mul(6)?)?
            .checked_add(self.chars)?
            .checked_add(self.leap.checked_mul(time + 4)?)?
            .checked_add(self.standard)?
            .checked_add(self.utc)
    }
}

impl<'a> Zone<'a> {
    fn parse(data: &'a [u8]) -> Option<Self> {
        let first = Header::read(data)?;
        let version = *data.get(4)?;
        if !matches!(version, b'2' | b'3' | b'4') {
            return None;
        }
        let second = data.get(44usize.checked_add(first.data_len(4)?)?..)?;
        let header = Header::read(second)?;
        let body = second.get(44..)?;
        let (times, rest) = body.split_at_checked(header.transitions.checked_mul(8)?)?;
        let (indices, rest) = rest.split_at_checked(header.transitions)?;
        let (types, rest) = rest.split_at_checked(header.types.checked_mul(6)?)?;
        let abbreviations = rest.get(..header.chars)?;
        let footer = body.get(header.data_len(8)?..)?;
        let rule = std::str::from_utf8(footer)
            .ok()?
            .strip_prefix('\n')?
            .strip_suffix('\n')?;
        let future = if rule.is_empty() {
            None
        } else {
            Some(Posix::parse(rule)?)
        };
        Some(Self {
            times,
            indices,
            types,
            abbreviations,
            future,
        })
    }

    fn offset(&self, index: usize) -> Option<Offset<'a>> {
        let record = self.types.get(index * 6..index * 6 + 6)?;
        let seconds = i32::from_be_bytes(record[..4].try_into().ok()?);
        let raw = self.abbreviations.get(usize::from(record[5])..)?;
        let end = raw.iter().position(|&byte| byte == 0)?;
        let abbreviation = std::str::from_utf8(&raw[..end]).ok()?;
        Some(Offset {
            seconds,
            dst: record[4] != 0,
            abbreviation,
        })
    }

    fn transition(&self, index: usize) -> Option<i64> {
        Some(i64::from_be_bytes(
            self.times.get(index * 8..index * 8 + 8)?.try_into().ok()?,
        ))
    }

    fn at(&self, seconds: i64) -> Option<Offset<'a>> {
        let mut low = 0;
        let mut high = self.indices.len();
        while low < high {
            let mid = low + (high - low) / 2;
            if self.transition(mid)? <= seconds {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        if low == self.indices.len()
            && let Some(future) = &self.future
        {
            return future.at(seconds);
        }
        let index = low
            .checked_sub(1)
            .map_or(0, |i| usize::from(self.indices[i]));
        self.offset(index)
    }

    fn resolve(&self, local: i64) -> Option<(i64, i64, i64)> {
        let mut earliest = None;
        let mut latest = None;
        for seconds in (0..self.types.len() / 6)
            .filter_map(|index| self.offset(index))
            .chain(self.future.iter().flat_map(Posix::offsets))
            .map(|offset| offset.seconds)
        {
            let candidate = local.checked_sub(i64::from(seconds) * 1_000_000)?;
            if (MO_TIME_MIN_US..=MO_TIME_MAX_US).contains(&candidate)
                && self.at(candidate.div_euclid(1_000_000))?.seconds == seconds
            {
                earliest = Some(earliest.map_or(candidate, |old: i64| old.min(candidate)));
                latest = Some(latest.map_or(candidate, |old: i64| old.max(candidate)));
            }
        }
        if let Some(first) = earliest {
            let last = latest?;
            return Some((i64::from(first != last), first, last));
        }
        let gap = |seconds: i64| {
            let instant = seconds.checked_mul(1_000_000)?;
            let before = self.at(seconds.checked_sub(1)?)?;
            let after = self.at(seconds)?;
            let left = instant.checked_add(i64::from(before.seconds) * 1_000_000)?;
            let right = instant.checked_add(i64::from(after.seconds) * 1_000_000)?;
            (left <= local && local < right).then_some((2, instant.checked_sub(1)?, instant))
        };
        (0..self.indices.len())
            .filter_map(|index| self.transition(index))
            .find_map(gap)
            .or_else(|| {
                let future = self.future.as_ref()?;
                let year = year_at(local.div_euclid(1_000_000))?;
                (year - 1..=year + 1)
                    .flat_map(|y| future.transitions(y))
                    .find_map(|(at, _)| gap(at))
            })
    }
}

#[derive(Clone, Copy)]
enum Day {
    Julian(i64),
    Ordinal(i64),
    Month { month: i64, week: i64, weekday: i64 },
}

#[derive(Clone, Copy)]
struct Rule {
    day: Day,
    seconds: i64,
    basis: u8,
}

struct Posix<'a> {
    standard: Offset<'a>,
    daylight: Option<(Offset<'a>, Rule, Rule)>,
}

impl<'a> Posix<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let (name, rest) = abbreviation(text)?;
        let (west, rest) = clock(rest)?;
        let standard = Offset {
            abbreviation: name,
            seconds: i32::try_from(-west).ok()?,
            dst: false,
        };
        if rest.is_empty() {
            return Some(Self {
                standard,
                daylight: None,
            });
        }
        let (name, rest) = abbreviation(rest)?;
        let (east, rest) = if rest.starts_with(',') {
            (standard.seconds.checked_add(3600)?, rest)
        } else {
            let (west, remaining) = clock(rest)?;
            (i32::try_from(-west).ok()?, remaining)
        };
        let (start, end) = rest.strip_prefix(',')?.split_once(',')?;
        let daylight = Offset {
            abbreviation: name,
            seconds: east,
            dst: true,
        };
        Some(Self {
            standard,
            daylight: Some((daylight, Rule::parse(start)?, Rule::parse(end)?)),
        })
    }

    fn offsets(&self) -> impl Iterator<Item = Offset<'a>> {
        [
            Some(self.standard),
            self.daylight.map(|(offset, _, _)| offset),
        ]
        .into_iter()
        .flatten()
    }

    fn transitions(&self, year: i64) -> impl Iterator<Item = (i64, Offset<'a>)> {
        self.daylight
            .into_iter()
            .flat_map(move |(dst, start, end)| {
                let standard = i64::from(self.standard.seconds);
                [
                    (start.instant(year, standard, standard), dst),
                    (
                        end.instant(year, standard, i64::from(dst.seconds)),
                        self.standard,
                    ),
                ]
            })
    }

    fn at(&self, seconds: i64) -> Option<Offset<'a>> {
        if self.daylight.is_none() {
            return Some(self.standard);
        }
        let year = year_at(seconds)?;
        Some(
            (year - 1..=year + 1)
                .flat_map(|y| self.transitions(y))
                .filter(|(at, _)| *at <= seconds)
                .max_by_key(|(at, _)| *at)
                .map_or(self.standard, |(_, offset)| offset),
        )
    }
}

impl Rule {
    fn parse(text: &str) -> Option<Self> {
        let (day, time) = text.split_once('/').unwrap_or((text, "2"));
        let day = if let Some(raw) = day.strip_prefix('M') {
            let (month, rest) = raw.split_once('.')?;
            let (week, weekday) = rest.split_once('.')?;
            let (month, week, weekday) = (
                month.parse().ok()?,
                week.parse().ok()?,
                weekday.parse().ok()?,
            );
            if !(1..=12).contains(&month) || !(1..=5).contains(&week) || !(0..=6).contains(&weekday)
            {
                return None;
            }
            Day::Month {
                month,
                week,
                weekday,
            }
        } else if let Some(raw) = day.strip_prefix('J') {
            let raw = raw.parse().ok()?;
            if !(1..=365).contains(&raw) {
                return None;
            }
            Day::Julian(raw)
        } else {
            let raw = day.parse().ok()?;
            if !(0..=365).contains(&raw) {
                return None;
            }
            Day::Ordinal(raw)
        };
        let (seconds, suffix) = clock(time)?;
        let basis = match suffix {
            "" | "w" => b'w',
            "s" => b's',
            "u" | "g" | "z" => b'u',
            _ => return None,
        };
        Some(Self {
            day,
            seconds,
            basis,
        })
    }

    fn instant(self, year: i64, standard: i64, wall: i64) -> i64 {
        let first = days_from_civil(year, 1, 1);
        let day = match self.day {
            Day::Julian(day) => {
                let leap = days_from_civil(year + 1, 1, 1) - first == 366;
                first + day - 1 + i64::from(day >= 60 && leap)
            }
            Day::Ordinal(day) => first + day,
            Day::Month {
                month,
                week,
                weekday,
            } => {
                let start = days_from_civil(year, month, 1);
                let next = if month == 12 {
                    days_from_civil(year + 1, 1, 1)
                } else {
                    days_from_civil(year, month + 1, 1)
                };
                let offset = (weekday - (start + 4).rem_euclid(7)).rem_euclid(7);
                let day = start + offset + (week - 1) * 7;
                if day >= next { day - 7 } else { day }
            }
        };
        let reference = match self.basis {
            b'u' => 0,
            b's' => standard,
            _ => wall,
        };
        day * 86400 + self.seconds - reference
    }
}

fn abbreviation(text: &str) -> Option<(&str, &str)> {
    if let Some(inner) = text.strip_prefix('<') {
        return inner.split_once('>');
    }
    let length = text.bytes().take_while(u8::is_ascii_alphabetic).count();
    (length >= 3).then(|| text.split_at(length))
}

fn clock(text: &str) -> Option<(i64, &str)> {
    let (sign, body) = if let Some(body) = text.strip_prefix('-') {
        (-1, body)
    } else {
        (1, text.strip_prefix('+').unwrap_or(text))
    };
    let (hours, mut rest) = numeral(body)?;
    let mut seconds = hours.checked_mul(3600)?;
    for factor in [60, 1] {
        let Some(component) = rest.strip_prefix(':') else {
            break;
        };
        let (value, remaining) = numeral(component)?;
        if value >= 60 {
            return None;
        }
        seconds = seconds.checked_add(value * factor)?;
        rest = remaining;
    }
    Some((seconds * sign, rest))
}

fn numeral(text: &str) -> Option<(i64, &str)> {
    let length = text.bytes().take_while(u8::is_ascii_digit).count();
    Some((text[..length].parse().ok()?, &text[length..]))
}

fn year_at(seconds: i64) -> Option<i64> {
    let mut text = String::new();
    let micros = seconds
        .checked_mul(1_000_000)?
        .clamp(MO_TIME_MIN_US, MO_TIME_MAX_US);
    format_time(&mut text, micros);
    text.get(..4)?.parse().ok()
}

const RES_UNIQUE: u32 = 0;
const RES_AMBIGUOUS: u32 = 1;
const RES_SKIPPED: u32 = 2;

fn time_in_range(micros: i64) -> Option<i64> {
    (MO_TIME_MIN_US..=MO_TIME_MAX_US)
        .contains(&micros)
        .then_some(micros)
}

pub(crate) fn call(
    heap: &Heap,
    types: &TypeTable,
    prim: PrimId,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, PrimError> {
    let name = args[0].as_text();
    let instant = args[1].as_time();
    let zone = jiff_tzdb::get(name).and_then(|(_, data)| Zone::parse(data));
    let target_ty = types.get(result_ty).cases[1].fields[0].ty;
    let value = match prim {
        PrimId::TzAtZone => zone
            .and_then(|zone| zone.at(instant.div_euclid(1_000_000)))
            .and_then(|offset| {
                let offset_us = i64::from(offset.seconds).checked_mul(1_000_000)?;
                let civil = time_in_range(instant.checked_add(offset_us)?)?;
                Some((offset, civil))
            })
            .map(|(offset, civil)| {
                let abbreviation = heap.alloc_text(offset.abbreviation.into())?;
                make_record(
                    heap,
                    types,
                    target_ty,
                    vec![
                        Value::Time(instant),
                        Value::Time(civil),
                        Value::Int(i64::from(offset.seconds)),
                        Value::Bool(offset.dst),
                        abbreviation,
                    ],
                )
            })
            .transpose()?,
        PrimId::TzResolveLocalZone => zone
            .and_then(|zone| zone.resolve(instant))
            .and_then(|(status, first, last)| {
                Some((status, time_in_range(first)?, time_in_range(last)?))
            })
            .map(|(status, first, last)| match status {
                0 => Ok(heap.make_case(types, target_ty, RES_UNIQUE, vec![Value::Time(first)])?),
                1 => Ok(heap.make_case(
                    types,
                    target_ty,
                    RES_AMBIGUOUS,
                    vec![Value::Time(first), Value::Time(last)],
                )?),
                2 => Ok(heap.make_case(
                    types,
                    target_ty,
                    RES_SKIPPED,
                    vec![Value::Time(first), Value::Time(last)],
                )?),
                _ => Err(PrimError::Outside("invalid time zone resolution status")),
            })
            .transpose()?,
        _ => unreachable!("unexpected time zone primitive {prim:?}"),
    };
    Ok(heap.make_option(types, result_ty, value)?)
}

#[cfg(test)]
mod tests {
    use super::{Posix, Rule, Zone};

    #[test]
    fn posix_rules_apply_leap_days_and_the_declared_time_basis() -> Result<(), &'static str> {
        let cases = [
            ("59/0w", 1_709_157_600),
            ("J60/0s", 1_709_247_600),
            ("M3.5.0/1u", 1_711_846_800),
            ("M3.5.0/1g", 1_711_846_800),
            ("M3.5.0/1z", 1_711_846_800),
        ];
        for (source, utc) in cases {
            let rule = Rule::parse(source).ok_or("valid POSIX transition rule was refused")?;
            assert_eq!(rule.instant(2024, 3600, 7200), utc, "{source}");
        }
        for invalid in [
            "M13.1.0",
            "M3.0.0",
            "M3.5.7",
            "J0",
            "J366",
            "366",
            "M3.5.0/1x",
        ] {
            assert!(Rule::parse(invalid).is_none(), "{invalid}");
        }
        let fixed = Posix::parse("<+0545>-5:45").ok_or("fixed fractional offset was refused")?;
        let offset = fixed.at(4_102_444_800).ok_or("fixed offset unavailable")?;
        assert_eq!(
            (offset.seconds, offset.dst, offset.abbreviation),
            (20_700, false, "+0545")
        );
        Ok(())
    }

    #[test]
    fn lord_howe_resolves_future_half_hour_gaps_and_folds() -> Result<(), &'static str> {
        let (_, data) = jiff_tzdb::get("Australia/Lord_Howe").ok_or("zone unavailable")?;
        let zone = Zone::parse(data).ok_or("zone data was refused")?;
        let january = zone.at(4_102_444_800).ok_or("January offset unavailable")?;
        let july = zone.at(4_118_083_200).ok_or("July offset unavailable")?;
        assert_eq!(
            (january.seconds, january.dst, january.abbreviation),
            (39_600, true, "+11")
        );
        assert_eq!(
            (july.seconds, july.dst, july.abbreviation),
            (37_800, false, "+1030")
        );

        let autumn_fold_us = 4_110_486_300_000_000;
        assert_eq!(
            zone.resolve(autumn_fold_us),
            Some((1, 4_110_446_700_000_000, 4_110_448_500_000_000))
        );
        let spring_gap_us = 4_126_212_900_000_000;
        let transition_us = 4_126_174_200_000_000;
        assert_eq!(
            zone.resolve(spring_gap_us),
            Some((2, transition_us - 1, transition_us))
        );
        Ok(())
    }
}
