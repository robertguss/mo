use std::collections::VecDeque;

use mo_bytecode::types::TypeTable;
use mo_bytecode::{BytecodeFile, CaseShape, ServiceDef, ServiceShape, TypeField, TypeKind};
use mo_def::limits::{
    MO_LIMIT_MCP_BIGINT_DIGITS, MO_LIMIT_MCP_BODY_BYTES, MO_LIMIT_MCP_RESPONSE_BYTES,
    MO_LIMIT_MCP_RESPONSE_NODES, MO_LIMIT_MCP_VALUE_DEPTH,
};
use mo_heap::table::{MoMap, MoSet};
use mo_heap::{Heap, HeapObj, Value};
use mo_prim::{parse_bigint_text, parse_decimal_str, parse_float, parse_int_str, parse_time};

use crate::json::{JsonValue, find_json_field};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecError {
    Invalid,
    Memory,
    Limit,
}

fn find_shape(service: &ServiceDef, ty: u32) -> Option<&ServiceShape> {
    service
        .shapes
        .binary_search_by_key(&ty, |s| s.ty)
        .ok()
        .map(|i| &service.shapes[i])
}

#[must_use]
pub fn case_field(types: &TypeTable, ty: u32, val: &Value, field: usize) -> Option<Value> {
    let tag = val.as_tag();
    let case = types.get(ty).cases.get(tag as usize)?;
    match types.case_shape(ty, tag) {
        CaseShape::Empty => None,
        CaseShape::Inline => match val {
            Value::ChoiceInline { tag: choice, bits } if field == 0 => {
                let fty = case.fields.first()?.ty;
                Some(mo_heap::hash::inline_payload_to_value(
                    choice.payload(*bits),
                    types.get(fty).kind,
                ))
            }
            _ => None,
        },
        CaseShape::Ref => match val {
            Value::ChoiceRef { payload, .. } if field == 0 => Some(Value::Ref(payload.clone())),
            _ => None,
        },
        CaseShape::Boxed => match val {
            Value::ChoiceRef { payload, .. } => match payload.obj() {
                HeapObj::CaseBlock { fields, .. } => fields.get(field).cloned(),
                _ => None,
            },
            _ => None,
        },
    }
}

pub fn decode_tool_arguments(
    file: &BytecodeFile,
    service: &ServiceDef,
    tool_idx: usize,
    args_json: &JsonValue,
    heap: &Heap,
) -> Result<Vec<Value>, CodecError> {
    let tool = service.tools.get(tool_idx).ok_or(CodecError::Invalid)?;
    let input = args_json.as_object().ok_or(CodecError::Invalid)?;
    if input.len() != tool.argument_types.len() {
        return Err(CodecError::Invalid);
    }
    let mut out = Vec::with_capacity(tool.argument_types.len());
    for (&name_idx, &ty) in tool.argument_names.iter().zip(&tool.argument_types) {
        let name = file.string(name_idx);
        let item = find_json_field(input, name).ok_or(CodecError::Invalid)?;
        out.push(decode_value(
            &file.types,
            service,
            heap,
            ty,
            item,
            MO_LIMIT_MCP_VALUE_DEPTH as usize,
        )?);
    }
    Ok(out)
}

fn decode_named_fields(
    types: &TypeTable,
    service: &ServiceDef,
    heap: &Heap,
    fields: &[TypeField],
    json: &JsonValue,
    depth: usize,
) -> Result<Vec<Value>, CodecError> {
    let input = json.as_object().ok_or(CodecError::Invalid)?;
    if input.len() != fields.len() {
        return Err(CodecError::Invalid);
    }
    let mut values = Vec::with_capacity(fields.len());
    for field in fields {
        let name = field.name.as_deref().unwrap_or("");
        let item = find_json_field(input, name).ok_or(CodecError::Invalid)?;
        values.push(decode_value(types, service, heap, field.ty, item, depth)?);
    }
    Ok(values)
}

fn decode_value(
    types: &TypeTable,
    service: &ServiceDef,
    heap: &Heap,
    ty: u32,
    json: &JsonValue,
    depth: usize,
) -> Result<Value, CodecError> {
    if depth == 0 {
        return Err(CodecError::Limit);
    }
    let t = types.get(ty);
    match t.kind {
        TypeKind::Unit => match json {
            JsonValue::Null => Ok(Value::Unit),
            _ => Err(CodecError::Invalid),
        },
        TypeKind::Bool => match json {
            JsonValue::Bool(b) => Ok(Value::Bool(*b)),
            _ => Err(CodecError::Invalid),
        },
        TypeKind::Byte => decode_byte_json(json)
            .map(Value::Byte)
            .ok_or(CodecError::Invalid),
        TypeKind::Int => {
            let s = json.as_str().ok_or(CodecError::Invalid)?;
            parse_int_str(s.as_bytes())
                .map(Value::Int)
                .ok_or(CodecError::Invalid)
        }
        TypeKind::Float => {
            let s = json.as_str().ok_or(CodecError::Invalid)?;
            parse_float(s).map(Value::Float).ok_or(CodecError::Invalid)
        }
        TypeKind::Char => {
            let s = json.as_str().ok_or(CodecError::Invalid)?;
            let mut chars = s.chars();
            let c = chars.next().ok_or(CodecError::Invalid)?;
            if chars.next().is_some() {
                return Err(CodecError::Invalid);
            }
            Ok(Value::Char(c))
        }
        TypeKind::Time => {
            let s = json.as_str().ok_or(CodecError::Invalid)?;
            parse_time(s.as_bytes())
                .map(Value::Time)
                .ok_or(CodecError::Invalid)
        }
        TypeKind::Duration => {
            let s = json.as_str().ok_or(CodecError::Invalid)?;
            parse_int_str(s.as_bytes())
                .map(Value::Duration)
                .ok_or(CodecError::Invalid)
        }
        TypeKind::Decimal => {
            let s = json.as_str().ok_or(CodecError::Invalid)?;
            let d = parse_decimal_str(s.as_bytes()).ok_or(CodecError::Invalid)?;
            heap.decimal(d).map_err(|_| CodecError::Memory)
        }
        TypeKind::Text => {
            let s = json.as_str().ok_or(CodecError::Invalid)?;
            if s.len() as u64 > MO_LIMIT_MCP_BODY_BYTES {
                return Err(CodecError::Limit);
            }
            heap.alloc_text(s.to_string())
                .map_err(|_| CodecError::Memory)
        }
        TypeKind::Bytes => {
            let items = json.as_array().ok_or(CodecError::Invalid)?;
            if items.len() as u64 > MO_LIMIT_MCP_BODY_BYTES {
                return Err(CodecError::Limit);
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(decode_byte_json(item).ok_or(CodecError::Invalid)?);
            }
            heap.alloc_bytes(out).map_err(|_| CodecError::Memory)
        }
        TypeKind::BigInt => {
            let s = json.as_str().ok_or(CodecError::Invalid)?;
            let digits_len = s.strip_prefix('-').unwrap_or(s).len();
            if digits_len == 0 || digits_len as u64 > MO_LIMIT_MCP_BIGINT_DIGITS {
                return Err(CodecError::Invalid);
            }
            match parse_bigint_text(heap, s.as_bytes()) {
                Ok(Some(v)) => Ok(v),
                Ok(None) => Err(CodecError::Invalid),
                Err(_) => Err(CodecError::Memory),
            }
        }
        TypeKind::Range => {
            let obj = json.as_object().ok_or(CodecError::Invalid)?;
            if obj.len() != 2 {
                return Err(CodecError::Invalid);
            }
            let a = find_json_field(obj, "start")
                .and_then(JsonValue::as_str)
                .and_then(|s| parse_int_str(s.as_bytes()))
                .ok_or(CodecError::Invalid)?;
            let b = find_json_field(obj, "end")
                .and_then(JsonValue::as_str)
                .and_then(|s| parse_int_str(s.as_bytes()))
                .ok_or(CodecError::Invalid)?;
            heap.range(a, b).map_err(|_| CodecError::Memory)
        }
        TypeKind::Tuple => {
            let items = json.as_array().ok_or(CodecError::Invalid)?;
            if items.len() != t.parameters.len() {
                return Err(CodecError::Invalid);
            }
            let mut built = Vec::with_capacity(items.len());
            for (&pty, item) in t.parameters.iter().zip(items) {
                built.push(decode_value(types, service, heap, pty, item, depth - 1)?);
            }
            let layout = types.find_tuple_layout(ty).ok_or(CodecError::Invalid)?;
            heap.construct(types, layout, built)
                .map_err(|_| CodecError::Memory)
        }
        TypeKind::List => {
            let items = json.as_array().ok_or(CodecError::Invalid)?;
            let elem_ty = t.parameters[0];
            let mut built = VecDeque::with_capacity(items.len());
            for item in items {
                built.push_back(decode_value(
                    types,
                    service,
                    heap,
                    elem_ty,
                    item,
                    depth - 1,
                )?);
            }
            heap.alloc_list(built).map_err(|_| CodecError::Memory)
        }
        TypeKind::Set => {
            let items = json.as_array().ok_or(CodecError::Invalid)?;
            let elem_ty = t.parameters[0];
            let mut set = MoSet::new(elem_ty);
            for item in items {
                let v = decode_value(types, service, heap, elem_ty, item, depth - 1)?;
                set.add(types, heap, v).map_err(|_| CodecError::Memory)?;
            }
            if set.len() != items.len() {
                return Err(CodecError::Invalid);
            }
            heap.alloc_set(set).map_err(|_| CodecError::Memory)
        }
        TypeKind::Map => {
            let pairs = json.as_array().ok_or(CodecError::Invalid)?;
            let key_ty = t.parameters[0];
            let val_ty = t.parameters[1];
            let mut map = MoMap::new(key_ty, val_ty);
            for pair in pairs {
                let parts = pair.as_array().ok_or(CodecError::Invalid)?;
                if parts.len() != 2 {
                    return Err(CodecError::Invalid);
                }
                let k = decode_value(types, service, heap, key_ty, &parts[0], depth - 1)?;
                let v = decode_value(types, service, heap, val_ty, &parts[1], depth - 1)?;
                map.set(types, heap, k, v).map_err(|_| CodecError::Memory)?;
            }
            if map.len() != pairs.len() {
                return Err(CodecError::Invalid);
            }
            heap.alloc_map(map).map_err(|_| CodecError::Memory)
        }
        TypeKind::Record => {
            let built = decode_named_fields(types, service, heap, &t.fields, json, depth - 1)?;
            let layout = types.find_record_layout(ty).ok_or(CodecError::Invalid)?;
            heap.construct(types, layout, built)
                .map_err(|_| CodecError::Memory)
        }
        TypeKind::Choice => {
            let shape = find_shape(service, ty).ok_or(CodecError::Invalid)?;
            if shape.is_struct {
                let case_fields = &t.cases.first().ok_or(CodecError::Invalid)?.fields;
                let built =
                    decode_named_fields(types, service, heap, case_fields, json, depth - 1)?;
                return heap
                    .make_case(types, ty, 0, built)
                    .map_err(|_| CodecError::Memory);
            }
            let obj = json.as_object().ok_or(CodecError::Invalid)?;
            let case_name = find_json_field(obj, "case")
                .and_then(JsonValue::as_str)
                .ok_or(CodecError::Invalid)?;
            let (tag, case_def) = t
                .cases
                .iter()
                .enumerate()
                .find(|(_, c)| c.name == case_name)
                .ok_or(CodecError::Invalid)?;
            let built = if case_def.fields.is_empty() {
                if obj.len() != 1 {
                    return Err(CodecError::Invalid);
                }
                Vec::new()
            } else if shape.unnamed.get(tag).copied().unwrap_or(false) {
                if obj.len() != 2 {
                    return Err(CodecError::Invalid);
                }
                let input = find_json_field(obj, "value").ok_or(CodecError::Invalid)?;
                let v = decode_value(
                    types,
                    service,
                    heap,
                    case_def.fields[0].ty,
                    input,
                    depth - 1,
                )?;
                vec![v]
            } else {
                if obj.len() != 2 {
                    return Err(CodecError::Invalid);
                }
                let input = find_json_field(obj, "fields").ok_or(CodecError::Invalid)?;
                decode_named_fields(types, service, heap, &case_def.fields, input, depth - 1)?
            };
            heap.make_case(types, ty, tag as u32, built)
                .map_err(|_| CodecError::Memory)
        }
        TypeKind::Function | TypeKind::Env | TypeKind::Capability => Err(CodecError::Invalid),
    }
}

pub fn encode_value_json(
    types: &TypeTable,
    service: &ServiceDef,
    ty: u32,
    val: &Value,
) -> Result<JsonValue, CodecError> {
    let mut nodes = MO_LIMIT_MCP_RESPONSE_NODES as usize;
    encode_inner(
        types,
        service,
        ty,
        val,
        MO_LIMIT_MCP_VALUE_DEPTH as usize,
        &mut nodes,
    )
}

fn encode_inner(
    types: &TypeTable,
    service: &ServiceDef,
    ty: u32,
    val: &Value,
    depth: usize,
    nodes: &mut usize,
) -> Result<JsonValue, CodecError> {
    if depth == 0 || *nodes == 0 {
        return Err(CodecError::Limit);
    }
    *nodes -= 1;
    let t = types.get(ty);
    match t.kind {
        TypeKind::Unit => Ok(JsonValue::Null),
        TypeKind::Bool => Ok(JsonValue::Bool(val.as_bool())),
        TypeKind::Byte => Ok(JsonValue::int(i64::from(val.as_byte()))),
        TypeKind::Int => Ok(JsonValue::String(val.as_int().to_string())),
        TypeKind::Float => {
            let mut s = String::new();
            mo_heap::float::format_float(val.as_float(), &mut s);
            Ok(JsonValue::String(s))
        }
        TypeKind::Char => Ok(JsonValue::String(val.as_char().to_string())),
        TypeKind::Time => {
            let mut s = String::new();
            mo_heap::print::format_time(&mut s, val.as_time());
            Ok(JsonValue::String(s))
        }
        TypeKind::Duration => Ok(JsonValue::String(val.as_duration().to_string())),
        TypeKind::Decimal => {
            let mut s = String::new();
            mo_heap::print::format_decimal(&mut s, val.as_decimal());
            Ok(JsonValue::String(s))
        }
        TypeKind::Text => {
            let s = val.as_text();
            if s.len() as u64 > MO_LIMIT_MCP_RESPONSE_BYTES {
                return Err(CodecError::Limit);
            }
            Ok(JsonValue::String(s.to_string()))
        }
        TypeKind::Bytes => {
            let raw = val.as_bytes();
            if raw.len() as u64 > MO_LIMIT_MCP_RESPONSE_BYTES {
                return Err(CodecError::Limit);
            }
            if raw.len() > *nodes {
                return Err(CodecError::Limit);
            }
            *nodes -= raw.len();
            Ok(JsonValue::Array(
                raw.iter().map(|&b| JsonValue::int(i64::from(b))).collect(),
            ))
        }
        TypeKind::BigInt => {
            let (sign, mag) = val.as_bigint();
            if mag.len() as u64 > MO_LIMIT_MCP_RESPONSE_BYTES {
                return Err(CodecError::Limit);
            }
            let mut s = String::new();
            mo_heap::print::format_bigint(&mut s, sign, mag);
            if s.len() as u64 > MO_LIMIT_MCP_RESPONSE_BYTES {
                return Err(CodecError::Limit);
            }
            Ok(JsonValue::String(s))
        }
        TypeKind::Range => {
            let (a, b) = val.as_range();
            Ok(JsonValue::Object(vec![
                ("start".to_string(), JsonValue::String(a.to_string())),
                ("end".to_string(), JsonValue::String(b.to_string())),
            ]))
        }
        TypeKind::Tuple => {
            let HeapObj::Tuple { fields, .. } = val.as_heap_ref().obj() else {
                return Err(CodecError::Invalid);
            };
            if fields.len() != t.parameters.len() {
                return Err(CodecError::Invalid);
            }
            let mut out = Vec::with_capacity(fields.len());
            for (v, &pty) in fields.iter().zip(&t.parameters) {
                out.push(encode_inner(types, service, pty, v, depth - 1, nodes)?);
            }
            Ok(JsonValue::Array(out))
        }
        TypeKind::List => {
            let list = val.as_list();
            let ety = t.parameters[0];
            let mut out = Vec::with_capacity(list.len());
            for item in list {
                out.push(encode_inner(types, service, ety, item, depth - 1, nodes)?);
            }
            Ok(JsonValue::Array(out))
        }
        TypeKind::Set => {
            let set = val.as_set();
            let ety = t.parameters[0];
            let mut out = Vec::with_capacity(set.len());
            for item in set.iter() {
                out.push(encode_inner(types, service, ety, item, depth - 1, nodes)?);
            }
            Ok(JsonValue::Array(out))
        }
        TypeKind::Map => {
            let map = val.as_map();
            let kty = t.parameters[0];
            let vty = t.parameters[1];
            let mut out = Vec::with_capacity(map.len());
            for (k, v) in map.iter() {
                let kj = encode_inner(types, service, kty, k, depth - 1, nodes)?;
                let vj = encode_inner(types, service, vty, v, depth - 1, nodes)?;
                out.push(JsonValue::Array(vec![kj, vj]));
            }
            Ok(JsonValue::Array(out))
        }
        TypeKind::Record => {
            let HeapObj::Record { fields, .. } = val.as_heap_ref().obj() else {
                return Err(CodecError::Invalid);
            };
            encode_named_fields(types, service, &t.fields, fields, depth - 1, nodes)
        }
        TypeKind::Choice => {
            let shape = find_shape(service, ty).ok_or(CodecError::Invalid)?;
            let tag = val.as_tag() as usize;
            let case = t.cases.get(tag).ok_or(CodecError::Invalid)?;
            let mut field_vals = Vec::with_capacity(case.fields.len());
            for i in 0..case.fields.len() {
                field_vals.push(case_field(types, ty, val, i).ok_or(CodecError::Invalid)?);
            }
            if shape.is_struct {
                return encode_named_fields(
                    types,
                    service,
                    &case.fields,
                    &field_vals,
                    depth - 1,
                    nodes,
                );
            }
            let mut entries = vec![("case".to_string(), JsonValue::String(case.name.clone()))];
            if case.fields.is_empty() {
            } else if shape.unnamed.get(tag).copied().unwrap_or(false) {
                let v = encode_inner(
                    types,
                    service,
                    case.fields[0].ty,
                    &field_vals[0],
                    depth - 1,
                    nodes,
                )?;
                entries.push(("value".to_string(), v));
            } else {
                let f = encode_named_fields(
                    types,
                    service,
                    &case.fields,
                    &field_vals,
                    depth - 1,
                    nodes,
                )?;
                entries.push(("fields".to_string(), f));
            }
            Ok(JsonValue::Object(entries))
        }
        TypeKind::Function | TypeKind::Env | TypeKind::Capability => Err(CodecError::Invalid),
    }
}

fn encode_named_fields(
    types: &TypeTable,
    service: &ServiceDef,
    defs: &[TypeField],
    values: &[Value],
    depth: usize,
    nodes: &mut usize,
) -> Result<JsonValue, CodecError> {
    if defs.len() != values.len() {
        return Err(CodecError::Invalid);
    }
    let mut entries = Vec::with_capacity(defs.len());
    for (f, v) in defs.iter().zip(values) {
        let name = f.name.as_deref().unwrap_or("").to_string();
        entries.push((name, encode_inner(types, service, f.ty, v, depth, nodes)?));
    }
    Ok(JsonValue::Object(entries))
}

#[must_use]
pub fn decode_byte_json(json: &JsonValue) -> Option<u8> {
    let JsonValue::Number(raw) = json else {
        return None;
    };
    parse_byte_number(raw.as_bytes())
}

#[must_use]
pub fn parse_byte_number(bytes: &[u8]) -> Option<u8> {
    if bytes.is_empty() {
        return None;
    }
    let negative = bytes[0] == b'-';
    let mut at = usize::from(negative);
    let mut digits = 0i64;
    let mut point = -1i64;
    let mut first = -1i64;
    let mut last = -1i64;
    let mut first_at = 0usize;
    let mut last_at = 0usize;
    while at < bytes.len() {
        let c = bytes[at];
        if matches!(c, b'E' | b'e') {
            break;
        }
        if c == b'.' {
            point = digits;
        } else {
            if c != b'0' {
                if first == -1 {
                    first = digits;
                    first_at = at;
                }
                last = digits;
                last_at = at;
            }
            digits += 1;
        }
        at += 1;
    }
    if first == -1 {
        return Some(0);
    }
    if negative || last - first >= 3 {
        return None;
    }
    if point == -1 {
        point = digits;
    }
    let mut exponent = 0i64;
    if at < bytes.len() {
        at += 1;
        let minus = bytes.get(at) == Some(&b'-');
        if matches!(bytes.get(at), Some(b'-' | b'+')) {
            at += 1;
        }
        while bytes.get(at) == Some(&b'0') {
            at += 1;
        }
        let bound = (bytes.len() as i64) + 3;
        if bytes.len() - at > bound.to_string().len() {
            return None;
        }
        while at < bytes.len() {
            let d = bytes[at];
            if !d.is_ascii_digit() {
                return None;
            }
            exponent = exponent * 10 + i64::from(d - b'0');
            if exponent > bound {
                return None;
            }
            at += 1;
        }
        if minus {
            exponent = -exponent;
        }
    }
    let zeroes = point + exponent - last - 1;
    let size = point + exponent - first;
    if zeroes < 0 || !(1..=3).contains(&size) {
        return None;
    }
    let mut result = 0u32;
    for &c in &bytes[first_at..=last_at] {
        if c != b'.' {
            if !c.is_ascii_digit() {
                return None;
            }
            result = result * 10 + u32::from(c - b'0');
        }
    }
    for _ in 0..zeroes {
        result *= 10;
    }
    u8::try_from(result).ok()
}
