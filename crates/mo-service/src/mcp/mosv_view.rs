use mo_bytecode::BigIntSign;
use mo_def::limits::MO_LIMIT_SAVED_DEPTH;
use mo_host::websocket::encode_base64;

use crate::json::JsonValue;

struct SavedGroup {
    name: String,
    unnamed: bool,
    fields: Vec<(String, usize)>,
}

struct SavedType {
    tag: u8,
    name: String,
    parameters: Vec<usize>,
    groups: Vec<SavedGroup>,
}

struct Rendered {
    value: Option<JsonValue>,
    next: Option<usize>,
    left: usize,
    complete: bool,
}

fn read_u32(bytes: &[u8], at: usize) -> Option<usize> {
    let slice = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]) as usize)
}

fn read_i64(bytes: &[u8], at: usize) -> Option<i64> {
    let slice = bytes.get(at..at.checked_add(8)?)?;
    Some(i64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn read_utf8(bytes: &[u8], at: usize, size: usize) -> Option<String> {
    let slice = bytes.get(at..at.checked_add(size)?)?;
    std::str::from_utf8(slice).ok().map(str::to_string)
}

fn read_named(bytes: &[u8], at: usize) -> Option<(String, usize)> {
    let size = read_u32(bytes, at)?;
    let start = at.checked_add(4)?;
    let value = read_utf8(bytes, start, size)?;
    Some((value, start.checked_add(size)?))
}

fn parse_schema(
    bytes: &[u8],
    at: usize,
    types: &mut Vec<SavedType>,
    depth: usize,
) -> Option<(usize, usize)> {
    if depth > MO_LIMIT_SAVED_DEPTH as usize {
        return None;
    }
    let tag = *bytes.get(at)?;
    if tag == 255 {
        let index = read_u32(bytes, at + 1)?;
        if index >= types.len() {
            return None;
        }
        return Some((index, at + 5));
    }
    if tag > 18 {
        return None;
    }
    let index = types.len();
    types.push(SavedType {
        tag,
        name: String::new(),
        parameters: Vec::new(),
        groups: Vec::new(),
    });
    let mut offset = at + 1;
    let mut name = String::new();
    if tag == 17 || tag == 18 {
        let (n, next) = read_named(bytes, offset)?;
        name = n;
        offset = next;
    }
    let param_count = read_u32(bytes, offset)?;
    offset = offset.checked_add(4)?;
    let mut parameters = Vec::with_capacity(param_count.min(64));
    for _ in 0..param_count {
        let (child, next) = parse_schema(bytes, offset, types, depth + 1)?;
        parameters.push(child);
        offset = next;
    }
    let groups_count = read_u32(bytes, offset)?;
    offset = offset.checked_add(4)?;
    let mut groups = Vec::with_capacity(groups_count.min(64));
    for _ in 0..groups_count {
        let mut group_name = String::new();
        let mut unnamed = false;
        if tag == 18 {
            let (gn, next) = read_named(bytes, offset)?;
            group_name = gn;
            unnamed = *bytes.get(next)? != 0;
            offset = next.checked_add(1)?;
        }
        let fields_count = read_u32(bytes, offset)?;
        offset = offset.checked_add(4)?;
        let mut fields = Vec::with_capacity(fields_count.min(64));
        for _ in 0..fields_count {
            let (fname, next) = read_named(bytes, offset)?;
            let (child, finish) = parse_schema(bytes, next, types, depth + 1)?;
            fields.push((fname, child));
            offset = finish;
        }
        groups.push(SavedGroup {
            name: group_name,
            unnamed,
            fields,
        });
    }
    types[index] = SavedType {
        tag,
        name,
        parameters,
        groups,
    };
    Some((index, offset))
}

fn stopped(left: usize) -> Rendered {
    Rendered {
        value: None,
        next: None,
        left,
        complete: false,
    }
}

fn omitted_bytes(size: usize, next: usize, left: usize) -> Rendered {
    let marker = JsonValue::Object(vec![(
        "truncated_bytes".to_string(),
        JsonValue::uint(size as u64),
    )]);
    let cost = marker.compact_byte_len();
    if cost > left {
        return stopped(left);
    }
    Rendered {
        value: Some(marker),
        next: Some(next),
        left: left - cost,
        complete: false,
    }
}

fn render_scalar(bytes: &[u8], at: usize, tag: u8, budget: usize) -> Option<Rendered> {
    let mut next = at;
    let mut size: Option<usize> = None;
    let value = match tag {
        0 => JsonValue::Null,
        1 => {
            let n = *bytes.get(at)?;
            next += 1;
            JsonValue::Bool(n != 0)
        }
        2 => {
            let n = *bytes.get(at)?;
            next += 1;
            JsonValue::String(n.to_string())
        }
        3 | 7 => {
            let n = read_i64(bytes, at)?;
            next += 8;
            JsonValue::String(n.to_string())
        }
        6 => {
            let micros = read_i64(bytes, at)?;
            next += 8;
            let mut s = String::new();
            mo_heap::print::format_time(&mut s, micros);
            JsonValue::String(s)
        }
        9 => {
            let start = read_i64(bytes, at)?;
            let finish = read_i64(bytes, at + 8)?;
            next += 16;
            JsonValue::Object(vec![
                ("start".to_string(), JsonValue::String(start.to_string())),
                ("end".to_string(), JsonValue::String(finish.to_string())),
            ])
        }
        4 => {
            let raw = bytes.get(at..at + 8)?;
            let bits = u64::from_le_bytes([
                raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
            ]);
            next += 8;
            let f = f64::from_bits(bits);
            if f.is_nan() {
                JsonValue::string("NaN")
            } else if f == f64::INFINITY {
                JsonValue::string("Infinity")
            } else if f == f64::NEG_INFINITY {
                JsonValue::string("-Infinity")
            } else {
                let mut s = String::new();
                mo_heap::float::format_float(f, &mut s);
                JsonValue::Number(s)
            }
        }
        5 => {
            let code = u32::try_from(read_u32(bytes, at)?).ok()?;
            let c = char::from_u32(code)?;
            next += 4;
            JsonValue::String(c.to_string())
        }
        8 => {
            let raw = bytes.get(at..at + 16)?;
            let mut arr = [0u8; 16];
            arr.copy_from_slice(raw);
            let num = i128::from_le_bytes(arr);
            next += 16;
            let mut s = String::new();
            mo_heap::print::format_decimal(&mut s, num);
            JsonValue::String(s)
        }
        10 | 11 => {
            let sz = read_u32(bytes, at)?;
            let start = at.checked_add(4)?;
            let end = start.checked_add(sz)?;
            if end > bytes.len() {
                return None;
            }
            next = end;
            size = Some(sz);
            let least = if tag == 10 {
                sz.saturating_add(2)
            } else {
                sz.div_ceil(3).saturating_mul(4).saturating_add(13)
            };
            if least > budget {
                return Some(omitted_bytes(sz, next, budget));
            }
            if tag == 10 {
                JsonValue::String(read_utf8(bytes, start, sz)?)
            } else {
                JsonValue::Object(vec![(
                    "base64".to_string(),
                    JsonValue::String(encode_base64(&bytes[start..end])),
                )])
            }
        }
        12 => {
            let sign_byte = *bytes.get(at)?;
            let sz = read_u32(bytes, at + 1)?;
            let start = at.checked_add(5)?;
            let end = start.checked_add(sz)?;
            if end > bytes.len() {
                return None;
            }
            next = end;
            size = Some(sz);
            if sz.saturating_mul(5) / 2 + 3 > budget {
                return Some(omitted_bytes(sz, next, budget));
            }
            let mag = &bytes[start..end];
            let is_zero = mag.iter().all(|&b| b == 0);
            let sign = if is_zero {
                BigIntSign::Zero
            } else if sign_byte == 2 {
                BigIntSign::Negative
            } else {
                BigIntSign::Positive
            };
            let mut s = String::new();
            mo_heap::print::format_bigint(&mut s, sign, mag);
            JsonValue::String(s)
        }
        _ => return None,
    };
    let used = value.compact_byte_len();
    if used <= budget {
        Some(Rendered {
            value: Some(value),
            next: Some(next),
            left: budget - used,
            complete: true,
        })
    } else if let Some(sz) = size {
        Some(omitted_bytes(sz, next, budget))
    } else {
        Some(stopped(budget))
    }
}

fn child_type(kind: &SavedType, group: &SavedGroup, i: usize) -> Option<usize> {
    if kind.tag == 13 {
        kind.parameters.get(i).copied()
    } else if kind.tag >= 17 {
        group.fields.get(i).map(|(_, ty)| *ty)
    } else {
        kind.parameters.first().copied()
    }
}

fn is_struct_like(kind: &SavedType, group: &SavedGroup) -> bool {
    let before_paren = kind.name.split('(').next().unwrap_or("");
    let short = before_paren.rsplit('.').next().unwrap_or("");
    kind.tag == 17 || (kind.groups.len() == 1 && group.name == short)
}

fn walk_value(
    bytes: &[u8],
    at: usize,
    types: &[SavedType],
    index: usize,
    budget: usize,
    depth: usize,
) -> Option<Rendered> {
    if depth > MO_LIMIT_SAVED_DEPTH as usize {
        return None;
    }
    let kind = types.get(index)?;
    if kind.tag <= 12 {
        return render_scalar(bytes, at, kind.tag, budget);
    }
    if kind.tag > 18 {
        return None;
    }
    let mut offset = at;
    let mut group_index = 0usize;
    if kind.tag == 18 {
        group_index = read_u32(bytes, offset)?;
        offset = offset.checked_add(4)?;
    }
    let count = read_u32(bytes, offset)?;
    offset = offset.checked_add(4)?;
    let group = kind.groups.get(group_index)?;
    if kind.tag == 13 || kind.tag >= 17 {
        let expected = if kind.tag == 13 {
            kind.parameters.len()
        } else {
            group.fields.len()
        };
        if count != expected {
            return None;
        }
    }
    let overhead = 128 + (kind.name.len() + group.name.len()) * 6;
    if budget < overhead {
        return Some(stopped(budget));
    }
    let mut left = budget - overhead;
    let mut array = Vec::new();
    let mut fields: Vec<(String, JsonValue)> = Vec::new();
    let mut complete = true;
    let mut shown = 0usize;
    for i in 0..count {
        let separator = if kind.tag >= 17 {
            group.fields.get(i)?.0.len() * 6 + 4
        } else if kind.tag == 16 {
            4
        } else {
            1
        };
        if separator > left {
            break;
        }
        left -= separator;
        let item = if kind.tag == 16 {
            render_pair(bytes, offset, types, kind, left, depth + 1)?
        } else {
            let cty = child_type(kind, group, i)?;
            walk_value(bytes, offset, types, cty, left, depth + 1)?
        };
        left = item.left;
        let Some(val) = item.value else {
            break;
        };
        if kind.tag >= 17 {
            fields.push((group.fields[i].0.clone(), val));
        } else {
            array.push(val);
        }
        shown = i + 1;
        complete = complete && item.complete;
        let Some(next_off) = item.next else {
            offset = usize::MAX;
            break;
        };
        offset = next_off;
    }
    let omitted = count - shown;
    let value = if kind.tag >= 17 {
        let mut metadata = vec![("type".to_string(), JsonValue::String(kind.name.clone()))];
        if !is_struct_like(kind, group) {
            metadata.push(("case".to_string(), JsonValue::String(group.name.clone())));
        }
        let is_payload =
            group.fields.len() == 1 && (group.unnamed || group.fields[0].0.as_str() == "0");
        if is_payload && shown == 1 {
            metadata.push(("value".to_string(), fields.remove(0).1));
        } else if !is_payload && !group.fields.is_empty() {
            metadata.push(("fields".to_string(), JsonValue::Object(fields)));
        }
        if omitted > 0 {
            metadata.push(("truncated".to_string(), JsonValue::uint(omitted as u64)));
        }
        JsonValue::Object(metadata)
    } else if omitted > 0 {
        JsonValue::Object(vec![
            ("items".to_string(), JsonValue::Array(array)),
            ("truncated".to_string(), JsonValue::uint(omitted as u64)),
        ])
    } else {
        JsonValue::Array(array)
    };
    Some(Rendered {
        value: Some(value),
        next: (omitted == 0 && offset != usize::MAX).then_some(offset),
        left,
        complete: complete && omitted == 0,
    })
}

fn render_pair(
    bytes: &[u8],
    at: usize,
    types: &[SavedType],
    kind: &SavedType,
    budget: usize,
    depth: usize,
) -> Option<Rendered> {
    let kty = *kind.parameters.first()?;
    let vty = *kind.parameters.get(1)?;
    let key = walk_value(bytes, at, types, kty, budget, depth)?;
    let (Some(kval), Some(knext)) = (key.value, key.next) else {
        return Some(stopped(key.left));
    };
    let val = walk_value(bytes, knext, types, vty, key.left, depth)?;
    let Some(vval) = val.value else {
        return Some(stopped(val.left));
    };
    Some(Rendered {
        value: Some(JsonValue::Array(vec![kval, vval])),
        next: val.next,
        left: val.left,
        complete: key.complete && val.complete,
    })
}

fn fixed_width(types: &[SavedType], index: usize, fuel: usize) -> (Option<usize>, usize) {
    if fuel == 0 {
        return (None, 0);
    }
    let Some(kind) = types.get(index) else {
        return (None, 0);
    };
    let tag = kind.tag;
    if tag <= 12 {
        let fixed = match tag {
            0 => Some(0),
            1 | 2 => Some(1),
            5 => Some(4),
            3 | 4 | 6 | 7 => Some(8),
            8 | 9 => Some(16),
            _ => None,
        };
        return (fixed, fuel - 1);
    }
    if tag != 13 && tag != 17 && !(tag == 18 && kind.groups.len() == 1) {
        return (None, fuel - 1);
    }
    let mut total = if tag == 18 { 8usize } else { 4usize };
    let mut left = fuel - 1;
    if tag == 13 {
        for &item in &kind.parameters {
            let (size, rest) = fixed_width(types, item, left);
            let Some(sz) = size else {
                return (None, rest);
            };
            total = match total.checked_add(sz) {
                Some(t) => t,
                None => return (None, rest),
            };
            left = rest;
        }
    } else {
        let Some(group) = kind.groups.first() else {
            return (None, left);
        };
        for &(_, item) in &group.fields {
            let (size, rest) = fixed_width(types, item, left);
            let Some(sz) = size else {
                return (None, rest);
            };
            total = match total.checked_add(sz) {
                Some(t) => t,
                None => return (None, rest),
            };
            left = rest;
        }
    }
    (Some(total), left)
}

fn stride_of(types: &[SavedType], kind: &SavedType) -> Option<usize> {
    if !(14..=16).contains(&kind.tag) {
        return None;
    }
    let first_ty = *kind.parameters.first()?;
    let (first, rest) = fixed_width(types, first_ty, 64);
    let first = first?;
    if kind.tag != 16 {
        return Some(first);
    }
    let second_ty = *kind.parameters.get(1)?;
    let (second, _) = fixed_width(types, second_ty, rest);
    first.checked_add(second?)
}

fn skip_value(
    bytes: &[u8],
    at: usize,
    types: &[SavedType],
    index: usize,
    depth: usize,
) -> Option<usize> {
    if depth > MO_LIMIT_SAVED_DEPTH as usize {
        return None;
    }
    let kind = types.get(index)?;
    let tag = kind.tag;
    if matches!(tag, 10..=12) {
        let header = if tag == 12 { 5usize } else { 4usize };
        let size = read_u32(bytes, at.checked_add(header - 4)?)?;
        let end = at.checked_add(header)?.checked_add(size)?;
        return (end <= bytes.len()).then_some(end);
    }
    if tag < 10 {
        let (size, _) = fixed_width(types, index, 1);
        let end = at.checked_add(size?)?;
        return (end <= bytes.len()).then_some(end);
    }
    if tag > 18 {
        return None;
    }
    let mut offset = at;
    let mut group_index = 0usize;
    if tag == 18 {
        group_index = read_u32(bytes, offset)?;
        offset = offset.checked_add(4)?;
    }
    let count = read_u32(bytes, offset)?;
    offset = offset.checked_add(4)?;
    let group = kind.groups.get(group_index)?;
    if tag == 13 || tag >= 17 {
        let expected = if tag == 13 {
            kind.parameters.len()
        } else {
            group.fields.len()
        };
        if count != expected {
            return None;
        }
    }
    if let Some(stride) = stride_of(types, kind) {
        let advance = count.checked_mul(stride)?;
        let end = offset.checked_add(advance)?;
        return (end <= bytes.len()).then_some(end);
    }
    for i in 0..count {
        let cty = child_type(kind, group, i)?;
        offset = skip_value(bytes, offset, types, cty, depth + 1)?;
        if tag == 16 {
            let vty = *kind.parameters.get(1)?;
            offset = skip_value(bytes, offset, types, vty, depth + 1)?;
        }
    }
    Some(offset)
}

fn locate_path(
    bytes: &[u8],
    at: usize,
    types: &[SavedType],
    index: usize,
    path: &[JsonValue],
    depth: usize,
) -> Option<(usize, usize, bool)> {
    if depth > MO_LIMIT_SAVED_DEPTH as usize {
        return None;
    }
    if path.is_empty() {
        return Some((at, index, false));
    }
    let kind = types.get(index)?;
    if !(13..=18).contains(&kind.tag) {
        return None;
    }
    let mut offset = at;
    let mut group_index = 0usize;
    if kind.tag == 18 {
        group_index = read_u32(bytes, offset)?;
        offset = offset.checked_add(4)?;
    }
    let count = read_u32(bytes, offset)?;
    offset = offset.checked_add(4)?;
    let group = kind.groups.get(group_index)?;
    let target = &path[0];
    let position = if kind.tag >= 17 {
        let name = target.as_str()?;
        group.fields.iter().position(|(fname, _)| fname == name)?
    } else {
        usize::try_from(target.as_whole_u64()?).ok()?
    };
    if position >= count {
        return None;
    }
    if let Some(stride) = stride_of(types, kind) {
        offset = offset.checked_add(position.checked_mul(stride)?)?;
        if offset > bytes.len() {
            return None;
        }
    } else {
        for i in 0..position {
            let cty = child_type(kind, group, i)?;
            offset = skip_value(bytes, offset, types, cty, depth + 1)?;
            if kind.tag == 16 {
                let vty = *kind.parameters.get(1)?;
                offset = skip_value(bytes, offset, types, vty, depth + 1)?;
            }
        }
    }
    let item = child_type(kind, group, position)?;
    if kind.tag == 16 {
        if path.len() == 1 {
            return Some((offset, index, true));
        }
        let part = path[1].as_whole_u64()?;
        if part == 0 {
            return locate_path(bytes, offset, types, item, &path[2..], depth + 1);
        }
        if part == 1 {
            let val_off = skip_value(bytes, offset, types, item, depth + 1)?;
            let vty = *kind.parameters.get(1)?;
            return locate_path(bytes, val_off, types, vty, &path[2..], depth + 1);
        }
        return None;
    }
    locate_path(bytes, offset, types, item, &path[1..], depth + 1)
}

fn render_saved_state(saved: &[u8], path: &[JsonValue], budget: usize) -> Option<Rendered> {
    if saved.len() < 9 || &saved[0..4] != b"MOSV" || saved[4] != 1 {
        return None;
    }
    let schema_size = read_u32(saved, 5)?;
    let schema_end = 9usize.checked_add(schema_size)?;
    if schema_end > saved.len() {
        return None;
    }
    let mut types = Vec::new();
    let (root, next) = parse_schema(saved, 9, &mut types, 0)?;
    if next != schema_end {
        return None;
    }
    let (at, index, is_pair) = locate_path(saved, next, &types, root, path, 0)?;
    if is_pair {
        render_pair(saved, at, &types, types.get(index)?, budget, 0)
    } else {
        walk_value(saved, at, &types, index, budget, 0)
    }
}

#[must_use]
pub fn render_state_view(
    saved: &[u8],
    path: &[JsonValue],
    budget: usize,
    sequence: u64,
) -> JsonValue {
    match render_saved_state(saved, path, budget) {
        Some(rendered) => JsonValue::Object(vec![
            (
                "state".to_string(),
                rendered.value.unwrap_or(JsonValue::Null),
            ),
            ("complete".to_string(), JsonValue::Bool(rendered.complete)),
            (
                "encoded_sequence".to_string(),
                JsonValue::String(sequence.to_string()),
            ),
            ("export_available".to_string(), JsonValue::Bool(true)),
            (
                "advice".to_string(),
                JsonValue::string(if rendered.complete {
                    "independent observations are not an atomic snapshot"
                } else {
                    "follow a truncated part with a path or use mo-export for complete saved bytes"
                }),
            ),
        ]),
        None => JsonValue::Object(vec![
            ("complete".to_string(), JsonValue::Bool(false)),
            (
                "unavailable".to_string(),
                JsonValue::string(if saved.is_empty() {
                    "encoded state unavailable in this service mode"
                } else {
                    "path not found or saved encoding unavailable"
                }),
            ),
        ]),
    }
}

#[must_use]
pub fn render_offline_value(saved: &[u8], budget: usize) -> String {
    match render_saved_state(saved, &[], budget) {
        Some(rendered) => {
            let has_value = rendered.value.is_some();
            JsonValue::Object(vec![
                (
                    "value".to_string(),
                    rendered.value.unwrap_or(JsonValue::Null),
                ),
                (
                    "complete".to_string(),
                    JsonValue::Bool(rendered.complete && has_value),
                ),
            ])
            .to_compact_json()
        }
        None => String::new(),
    }
}
