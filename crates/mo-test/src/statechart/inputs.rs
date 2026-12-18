use std::collections::BTreeSet;
use std::fmt::Write as _;

use mo_bytecode::types::TypeTable;
use mo_bytecode::{BigIntSign, BytecodeFile, TypeKind};
use mo_def::limits::{MO_LIMIT_SAVED_DEPTH, MO_LIMIT_STATECHART_INPUTS_PER_CALL};
use mo_heap::float::format_float;
use mo_heap::print::{format_decimal, format_time};
use mo_heap::saved::encode_canonical_value;
use mo_heap::{Heap, HeapObj, Value};

use crate::inputs::{InputLimits, InputResult, Inputs};
use crate::recovery::RECOVERY_EPOCH;

pub(super) struct HarvestedScalars {
    pub ints: Vec<i64>,
    pub texts: Vec<String>,
    pub future_times: Vec<i64>,
}

pub(super) fn harvest_scalars(
    types: &TypeTable,
    heap: &Heap,
    ty: u32,
    val: &Value,
    now_us: i64,
    depth: u32,
    out: &mut HarvestedScalars,
) {
    if depth > 8 || (out.ints.len() >= 16 && out.texts.len() >= 8 && out.future_times.len() >= 8) {
        return;
    }
    let td = types.get(ty);
    match td.kind {
        TypeKind::Int => {
            let n = val.as_int();
            if out.ints.len() < 16 && !out.ints.contains(&n) {
                out.ints.push(n);
            }
        }
        TypeKind::Time => {
            let t = val.as_time();
            if t > now_us && out.future_times.len() < 8 && !out.future_times.contains(&t) {
                out.future_times.push(t);
            }
        }
        TypeKind::Text => {
            let s = val.as_text();
            if s.len() <= 32 && out.texts.len() < 8 && !out.texts.iter().any(|x| x == s) {
                out.texts.push(s.to_string());
            }
        }
        TypeKind::Record => {
            if let Value::Ref(r) = val
                && let HeapObj::Record { fields, .. } = r.obj()
            {
                for (f, fv) in td.fields.iter().zip(fields.iter()) {
                    harvest_scalars(types, heap, f.ty, fv, now_us, depth + 1, out);
                }
            }
        }
        TypeKind::Tuple => {
            if let Value::Ref(r) = val
                && let HeapObj::Tuple { fields, .. } = r.obj()
            {
                for (&pty, fv) in td.parameters.iter().zip(fields.iter()) {
                    harvest_scalars(types, heap, pty, fv, now_us, depth + 1, out);
                }
            }
        }
        TypeKind::Choice => {
            let tag = val.as_tag();
            if let Some(case_def) = td.cases.get(tag as usize) {
                for (i, field) in case_def.fields.iter().enumerate() {
                    let fv = heap.extract_case_field(types, ty, val, tag, i as u32);
                    harvest_scalars(types, heap, field.ty, &fv, now_us, depth + 1, out);
                }
            }
        }
        TypeKind::List => {
            if let Value::Ref(r) = val
                && let HeapObj::List(list) = r.obj()
                && let Some(&elem_ty) = td.parameters.first()
            {
                for item in list.iter().take(4) {
                    harvest_scalars(types, heap, elem_ty, item, now_us, depth + 1, out);
                }
            }
        }
        TypeKind::Map => {
            if let Value::Ref(r) = val
                && let HeapObj::Map(map) = r.obj()
                && td.parameters.len() == 2
            {
                for (k, v) in map.iter().take(4) {
                    harvest_scalars(types, heap, td.parameters[0], k, now_us, depth + 1, out);
                    harvest_scalars(types, heap, td.parameters[1], v, now_us, depth + 1, out);
                }
            }
        }
        TypeKind::Set => {
            if let Value::Ref(r) = val
                && let HeapObj::Set(set) = r.obj()
                && let Some(&elem_ty) = td.parameters.first()
            {
                for k in set.iter().take(4) {
                    harvest_scalars(types, heap, elem_ty, k, now_us, depth + 1, out);
                }
            }
        }
        _ => {}
    }
}

fn combine_field_domains(field_domains: &[Vec<Value>], max_combos: usize) -> Vec<Vec<Value>> {
    if field_domains.is_empty() || field_domains.iter().any(Vec::is_empty) {
        return Vec::new();
    }
    let mut out: Vec<Vec<Value>> = Vec::new();
    let base: Vec<Value> = field_domains.iter().map(|d| d[0].clone()).collect();
    out.push(base.clone());
    if out.len() >= max_combos {
        return out;
    }
    for (pos, dom) in field_domains.iter().enumerate() {
        for val in dom.iter().skip(1).take(3) {
            if out.len() >= max_combos {
                return out;
            }
            let mut combo = base.clone();
            combo[pos] = val.clone();
            out.push(combo);
        }
    }
    let mut idx = vec![0usize; field_domains.len()];
    loop {
        if out.len() >= max_combos {
            break;
        }
        let non_zero_count = idx.iter().filter(|&&i| i != 0).count();
        if non_zero_count >= 2 {
            let combo: Vec<Value> = field_domains
                .iter()
                .zip(idx.iter())
                .map(|(dom, &i)| dom[i].clone())
                .collect();
            out.push(combo);
        }
        let mut pos = field_domains.len();
        while pos > 0 {
            pos -= 1;
            idx[pos] += 1;
            if idx[pos] < field_domains[pos].len().min(3) {
                break;
            }
            idx[pos] = 0;
            if pos == 0 {
                return out;
            }
        }
    }
    out
}

pub(super) fn small_values_for_type(
    types: &TypeTable,
    heap: &Heap,
    ty: u32,
    scalars: &HarvestedScalars,
    depth: u32,
) -> Option<Vec<Value>> {
    if depth > 2 {
        return None;
    }
    let td = types.get(ty);
    match td.kind {
        TypeKind::Unit => Some(vec![Value::Unit]),
        TypeKind::Bool => Some(vec![Value::Bool(true), Value::Bool(false)]),
        TypeKind::Int => {
            let mut vals = Vec::new();
            for &n in &scalars.ints {
                if vals.len() < 4 && !vals.contains(&n) {
                    vals.push(n);
                }
            }
            for n in [0i64, 1, -1, 2] {
                if !vals.contains(&n) {
                    vals.push(n);
                }
            }
            Some(vals.into_iter().take(6).map(Value::Int).collect())
        }
        TypeKind::Time => {
            let mut vals = Vec::new();
            for &t in &scalars.future_times {
                if vals.len() < 4 && !vals.contains(&t) {
                    vals.push(t);
                }
            }
            if !vals.contains(&RECOVERY_EPOCH) {
                vals.push(RECOVERY_EPOCH);
            }
            Some(vals.into_iter().take(4).map(Value::Time).collect())
        }
        TypeKind::Text => {
            let mut vals = Vec::new();
            for s in &scalars.texts {
                if vals.len() < 2 && !vals.contains(s) {
                    vals.push(s.clone());
                }
            }
            for s in ["a", ""] {
                if !vals.iter().any(|x| x == s) {
                    vals.push(s.to_string());
                }
            }
            let mut out = Vec::new();
            for s in vals.into_iter().take(4) {
                if let Ok(v) = heap.alloc_text(s) {
                    out.push(v);
                }
            }
            if out.is_empty() { None } else { Some(out) }
        }
        TypeKind::Record => {
            let layout = types.find_record_layout(ty)?;
            if td.fields.is_empty() {
                return heap
                    .construct(types, layout, Vec::new())
                    .ok()
                    .map(|v| vec![v]);
            }
            let mut field_domains = Vec::with_capacity(td.fields.len());
            for f in &td.fields {
                let dom = small_values_for_type(types, heap, f.ty, scalars, depth + 1)?;
                if dom.is_empty() {
                    return None;
                }
                field_domains.push(dom);
            }
            let mut out = Vec::new();
            for fields in combine_field_domains(&field_domains, 8) {
                if let Ok(v) = heap.construct(types, layout, fields) {
                    out.push(v);
                }
            }
            if out.is_empty() { None } else { Some(out) }
        }
        TypeKind::Tuple => {
            let layout = types.find_tuple_layout(ty)?;
            if td.parameters.is_empty() {
                return heap
                    .construct(types, layout, Vec::new())
                    .ok()
                    .map(|v| vec![v]);
            }
            let mut field_domains = Vec::with_capacity(td.parameters.len());
            for &pty in &td.parameters {
                let dom = small_values_for_type(types, heap, pty, scalars, depth + 1)?;
                if dom.is_empty() {
                    return None;
                }
                field_domains.push(dom);
            }
            let mut out = Vec::new();
            for fields in combine_field_domains(&field_domains, 8) {
                if let Ok(v) = heap.construct(types, layout, fields) {
                    out.push(v);
                }
            }
            if out.is_empty() { None } else { Some(out) }
        }
        TypeKind::Choice => {
            let mut out = Vec::new();
            let mut has_unbuilt_payload_case = false;
            for (tag, case_def) in td.cases.iter().enumerate() {
                if case_def.fields.is_empty() {
                    if let Ok(v) = heap.make_case(types, ty, tag as u32, Vec::new()) {
                        out.push(v);
                    }
                    continue;
                }
                let mut field_domains = Vec::with_capacity(case_def.fields.len());
                let mut all_ok = true;
                for f in &case_def.fields {
                    if let Some(dom) = small_values_for_type(types, heap, f.ty, scalars, depth + 1)
                        && !dom.is_empty()
                    {
                        field_domains.push(dom);
                    } else {
                        all_ok = false;
                        break;
                    }
                }
                if !all_ok {
                    has_unbuilt_payload_case = true;
                    continue;
                }
                let samples = combine_field_domains(&field_domains, 4);
                for args in samples {
                    if let Ok(v) = heap.make_case(types, ty, tag as u32, args) {
                        out.push(v);
                    }
                }
            }
            if out.is_empty() || has_unbuilt_payload_case {
                None
            } else {
                Some(out)
            }
        }
        _ => None,
    }
}

fn push_unique_candidate(
    types: &TypeTable,
    arg_types: &[u32],
    cap: usize,
    tuple: Vec<Value>,
    seen_keys: &mut BTreeSet<Vec<u8>>,
    results: &mut Vec<Vec<Value>>,
) {
    if results.len() >= cap {
        return;
    }
    let mut key = Vec::new();
    for (&ty, v) in arg_types.iter().zip(tuple.iter()) {
        let Ok(enc) = encode_canonical_value(types, ty, v, false) else {
            return;
        };
        key.extend_from_slice(&(enc.bytes.len() as u32).to_le_bytes());
        key.extend_from_slice(&enc.bytes);
    }
    if seen_keys.insert(key) {
        results.push(tuple);
    }
}

fn fill_cartesian_candidates(
    types: &TypeTable,
    arg_types: &[u32],
    domains: &[Vec<Value>],
    scalars: &HarvestedScalars,
    cap: usize,
    seen_keys: &mut BTreeSet<Vec<u8>>,
    results: &mut Vec<Vec<Value>>,
) {
    if domains.iter().any(Vec::is_empty) {
        return;
    }
    if arg_types.len() == 2
        && types.get(arg_types[0]).kind == TypeKind::Int
        && types.get(arg_types[1]).kind == TypeKind::Int
    {
        for &a in &scalars.ints {
            for &b in &scalars.ints {
                if a >= 0 && b >= 0 && results.len() < cap / 2 {
                    push_unique_candidate(
                        types,
                        arg_types,
                        cap,
                        vec![Value::Int(a), Value::Int(b)],
                        seen_keys,
                        results,
                    );
                }
            }
        }
    }
    for (arg_pos, dom) in domains.iter().enumerate() {
        for val in dom.iter().take(3) {
            if results.len() >= cap {
                break;
            }
            let mut tuple: Vec<Value> = domains.iter().map(|d| d[0].clone()).collect();
            tuple[arg_pos] = val.clone();
            push_unique_candidate(types, arg_types, cap, tuple, seen_keys, results);
        }
    }
    let mut idx = vec![0usize; domains.len()];
    loop {
        if results.len() >= cap {
            break;
        }
        let tuple: Vec<Value> = domains
            .iter()
            .zip(idx.iter())
            .map(|(dom, &i)| dom[i].clone())
            .collect();
        push_unique_candidate(types, arg_types, cap, tuple, seen_keys, results);
        let mut pos = domains.len();
        while pos > 0 {
            pos -= 1;
            idx[pos] += 1;
            if idx[pos] < domains[pos].len() {
                break;
            }
            idx[pos] = 0;
            if pos == 0 {
                return;
            }
        }
    }
}

pub(super) fn generate_tool_candidates(
    file: &BytecodeFile,
    heap: &Heap,
    tool_name: &str,
    arg_types: &[u32],
    scalars: &HarvestedScalars,
) -> Vec<Vec<Value>> {
    let cap = MO_LIMIT_STATECHART_INPUTS_PER_CALL as usize;
    if arg_types.is_empty() {
        return vec![Vec::new()];
    }
    let mut results: Vec<Vec<Value>> = Vec::new();
    let mut seen_keys: BTreeSet<Vec<u8>> = BTreeSet::new();

    let per_arg: Option<Vec<Vec<Value>>> = arg_types
        .iter()
        .map(|&ty| small_values_for_type(&file.types, heap, ty, scalars, 0))
        .collect();
    if let Some(domains) = per_arg {
        fill_cartesian_candidates(
            &file.types,
            arg_types,
            &domains,
            scalars,
            cap,
            &mut seen_keys,
            &mut results,
        );
    }

    if results.len() < cap {
        let mut limits = InputLimits {
            combinations: cap as u32,
            depth: 6,
            nodes: 64,
            elements: 3,
            bytes: 1024,
            ..InputLimits::default()
        };
        let half_depth = (MO_LIMIT_SAVED_DEPTH / 2) as u32;
        if limits.depth > half_depth {
            limits.depth = half_depth;
        }
        let seed_name = format!("statechart.{tool_name}");
        if let Ok(mut gen_inputs) =
            Inputs::init(&file.types, arg_types, seed_name.as_bytes(), limits, &[])
        {
            let mut empty_factories: [&mut dyn crate::inputs::InputFactory; 0] = [];
            for _ in 0..(cap * 2) {
                if results.len() >= cap {
                    break;
                }
                match gen_inputs.next(heap, &mut empty_factories) {
                    Ok((tuple, _)) => push_unique_candidate(
                        &file.types,
                        arg_types,
                        cap,
                        tuple,
                        &mut seen_keys,
                        &mut results,
                    ),
                    Err(InputResult::Done) | Err(_) => break,
                }
            }
        }
    }

    results
}

fn qualify_type_constructor(type_name: Option<&str>, actor_module: &str, short: &str) -> String {
    let Some(full) = type_name else {
        return short.to_string();
    };
    let head = full.split('(').next().unwrap_or(full);
    let Some((mod_prefix, _)) = head.rsplit_once('.') else {
        return short.to_string();
    };
    if mod_prefix == actor_module {
        short.to_string()
    } else {
        format!("{mod_prefix}.{short}")
    }
}

fn escape_mo_text(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '#' => out.push_str("\\#"),
            c if mo_def::is_invisible_scalar(c as u32) => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub(super) fn format_mo_literal(
    types: &TypeTable,
    heap: &Heap,
    ty: u32,
    val: &Value,
    actor_module: &str,
    depth: u32,
) -> Result<String, String> {
    if depth > 32 {
        return Err("value too deeply nested for Mo literal export".to_string());
    }
    let td = types.get(ty);
    match td.kind {
        TypeKind::Unit => Ok("Unit".to_string()),
        TypeKind::Bool => Ok(if val.as_bool() { "true" } else { "false" }.to_string()),
        TypeKind::Byte => Ok(format!("Byte.from_int({}) or stop \"byte\"", val.as_byte())),
        TypeKind::Char => Ok(format!(
            "(Char.from_code({}) or stop \"char\")",
            val.as_char() as u32
        )),
        TypeKind::Int => {
            let n = val.as_int();
            if n == i64::MIN {
                Ok("(-9223372036854775807 - 1)".to_string())
            } else {
                Ok(n.to_string())
            }
        }
        TypeKind::Float => {
            let f = val.as_float();
            if f.is_nan() {
                Ok("(0.0 / 0.0)".to_string())
            } else if f.is_infinite() {
                Ok(if f.is_sign_negative() {
                    "(-1.0 / 0.0)".to_string()
                } else {
                    "(1.0 / 0.0)".to_string()
                })
            } else {
                let mut s = String::new();
                format_float(f, &mut s);
                if !s.contains('.') && !s.contains('e') && !s.contains('E') {
                    s.push_str(".0");
                }
                Ok(s)
            }
        }
        TypeKind::Decimal => {
            let mut s = String::new();
            format_decimal(&mut s, val.as_decimal());
            Ok(format!("(Decimal.parse(\"{s}\") or stop \"decimal\")"))
        }
        TypeKind::BigInt => {
            let (sign, mag) = val.as_bigint();
            let mut dec = String::new();
            mo_heap::bigint::format_bigint(&mut dec, sign, mag);
            if matches!(sign, BigIntSign::Positive) && dec.is_empty() {
                dec.push('0');
            }
            Ok(format!("(BigInt.parse(\"{dec}\") or stop \"bigint\")"))
        }
        TypeKind::Text => Ok(escape_mo_text(val.as_text())),
        TypeKind::Bytes => {
            let items: Vec<String> = val.as_bytes().iter().map(|b| b.to_string()).collect();
            Ok(format!("Bytes.from_ints([{}])", items.join(", ")))
        }
        TypeKind::Range => {
            let (s, e) = val.as_range();
            let fmt_i = |n: i64| {
                if n == i64::MIN {
                    "(-9223372036854775807 - 1)".to_string()
                } else {
                    n.to_string()
                }
            };
            Ok(format!("({}..{})", fmt_i(s), fmt_i(e)))
        }
        TypeKind::Time => {
            let mut ts = String::new();
            format_time(&mut ts, val.as_time());
            Ok(format!("(Time.parse(\"{ts}\") or stop \"time\")"))
        }
        TypeKind::Duration => Ok(format_mo_duration(val.as_duration())),
        TypeKind::Tuple => {
            let Value::Ref(r) = val else {
                return Err("invalid tuple value".to_string());
            };
            let HeapObj::Tuple { fields, .. } = r.obj() else {
                return Err("invalid tuple object".to_string());
            };
            let mut parts = Vec::with_capacity(fields.len());
            for (&pty, fv) in td.parameters.iter().zip(fields.iter()) {
                parts.push(format_mo_literal(
                    types,
                    heap,
                    pty,
                    fv,
                    actor_module,
                    depth + 1,
                )?);
            }
            Ok(format!("({})", parts.join(", ")))
        }
        TypeKind::List => {
            let Value::Ref(r) = val else {
                return Err("invalid list value".to_string());
            };
            let HeapObj::List(list) = r.obj() else {
                return Err("invalid list object".to_string());
            };
            let Some(&elem_ty) = td.parameters.first() else {
                return Ok("[]".to_string());
            };
            let mut parts = Vec::with_capacity(list.len());
            for item in list.iter() {
                parts.push(format_mo_literal(
                    types,
                    heap,
                    elem_ty,
                    item,
                    actor_module,
                    depth + 1,
                )?);
            }
            Ok(format!("[{}]", parts.join(", ")))
        }
        TypeKind::Set => {
            let Value::Ref(r) = val else {
                return Err("invalid set value".to_string());
            };
            let HeapObj::Set(set) = r.obj() else {
                return Err("invalid set object".to_string());
            };
            let Some(&elem_ty) = td.parameters.first() else {
                return Ok("Set.empty".to_string());
            };
            let mut out = String::from("Set.empty");
            for item in set.iter() {
                let lit = format_mo_literal(types, heap, elem_ty, item, actor_module, depth + 1)?;
                let _ = write!(out, ".add({lit})");
            }
            Ok(out)
        }
        TypeKind::Map => {
            let Value::Ref(r) = val else {
                return Err("invalid map value".to_string());
            };
            let HeapObj::Map(map) = r.obj() else {
                return Err("invalid map object".to_string());
            };
            if map.is_empty() {
                return Ok("Map.empty".to_string());
            }
            let kty = td.parameters[0];
            let vty = td.parameters[1];
            let mut parts = Vec::with_capacity(map.len());
            for (k, v) in map.iter() {
                let kl = format_mo_literal(types, heap, kty, k, actor_module, depth + 1)?;
                let vl = format_mo_literal(types, heap, vty, v, actor_module, depth + 1)?;
                parts.push(format!("{kl}: {vl}"));
            }
            Ok(format!("{{{}}}", parts.join(", ")))
        }
        TypeKind::Record => {
            let Value::Ref(r) = val else {
                return Err("invalid record value".to_string());
            };
            let HeapObj::Record { fields, .. } = r.obj() else {
                return Err("invalid record object".to_string());
            };
            let raw_name = td.name.as_deref().unwrap_or("Record");
            let short = raw_name
                .split('(')
                .next()
                .unwrap_or(raw_name)
                .rsplit('.')
                .next()
                .unwrap_or(raw_name);
            let ctor = qualify_type_constructor(td.name.as_deref(), actor_module, short);
            let mut parts = Vec::with_capacity(fields.len());
            for (fdef, fv) in td.fields.iter().zip(fields.iter()) {
                let lit = format_mo_literal(types, heap, fdef.ty, fv, actor_module, depth + 1)?;
                if let Some(ref fname) = fdef.name {
                    parts.push(format!("{fname}: {lit}"));
                } else {
                    parts.push(lit);
                }
            }
            Ok(format!("{ctor}({})", parts.join(", ")))
        }
        TypeKind::Choice => {
            let tag = val.as_tag();
            let Some(case_def) = td.cases.get(tag as usize) else {
                return Err("invalid choice tag".to_string());
            };
            let ctor = if td.name.as_deref().is_some_and(|n| {
                n.starts_with("Option(") || n.starts_with("Result(") || n == "Ordering"
            }) {
                case_def.name.clone()
            } else {
                qualify_type_constructor(td.name.as_deref(), actor_module, &case_def.name)
            };
            if case_def.fields.is_empty() {
                return Ok(ctor);
            }
            let mut parts = Vec::with_capacity(case_def.fields.len());
            for (i, field) in case_def.fields.iter().enumerate() {
                let fv = heap.extract_case_field(types, ty, val, tag, i as u32);
                let lit = format_mo_literal(types, heap, field.ty, &fv, actor_module, depth + 1)?;
                if case_def.unnamed {
                    parts.push(lit);
                } else if let Some(ref fname) = field.name {
                    parts.push(format!("{fname}: {lit}"));
                } else {
                    parts.push(lit);
                }
            }
            Ok(format!("{ctor}({})", parts.join(", ")))
        }
        TypeKind::Function | TypeKind::Env | TypeKind::Capability => {
            Err("non-literal value type cannot be exported to Mo test".to_string())
        }
    }
}

pub(super) fn format_mo_duration(us: i64) -> String {
    if us == i64::MIN {
        return "((-9223372036854775807 - 1).microseconds)".to_string();
    }
    if us > 0 && us % 60_000_000 == 0 {
        let mins = us / 60_000_000;
        if mins == 1 {
            "1.minute".to_string()
        } else {
            format!("{mins}.minutes")
        }
    } else if us > 0 && us % 1_000_000 == 0 {
        let secs = us / 1_000_000;
        if secs == 1 {
            "1.second".to_string()
        } else {
            format!("{secs}.seconds")
        }
    } else if us > 0 && us % 1_000 == 0 {
        let ms = us / 1_000;
        if ms == 1 {
            "1.millisecond".to_string()
        } else {
            format!("{ms}.milliseconds")
        }
    } else {
        format!("{us}.microseconds")
    }
}
