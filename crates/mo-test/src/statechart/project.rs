use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use mo_bytecode::TypeKind;
use mo_bytecode::types::TypeTable;
use mo_def::limits::MO_LIMIT_SERVICE_WORK;
use mo_heap::saved::decode_value;
use mo_heap::{Heap, HeapObj, Value};
use mo_host::HostContext;
use mo_vm::{ControlledOutcome, Image, Limits, Process};

use super::{StatechartEdge, StatechartNode};

fn collect_enum_tags(
    types: &TypeTable,
    heap: &Heap,
    ty: u32,
    val: &Value,
    depth: u32,
    tags: &mut BTreeSet<String>,
) {
    if depth > 4 || tags.len() >= 6 {
        return;
    }
    let td = types.get(ty);
    match td.kind {
        TypeKind::Choice if td.cases.len() == 1 => {
            let case_def = &td.cases[0];
            for (i, field) in case_def.fields.iter().enumerate() {
                let fv = heap.extract_case_field(types, ty, val, 0, i as u32);
                collect_enum_tags(types, heap, field.ty, &fv, depth + 1, tags);
            }
        }
        TypeKind::Choice => {
            let tag = val.as_tag();
            if let Some(case_def) = td.cases.get(tag as usize) {
                tags.insert(case_def.name.clone());
            }
        }
        TypeKind::Record => {
            if let Value::Ref(r) = val
                && let HeapObj::Record { fields, .. } = r.obj()
            {
                for (f, fv) in td.fields.iter().zip(fields.iter()) {
                    collect_enum_tags(types, heap, f.ty, fv, depth + 1, tags);
                }
            }
        }
        _ => {}
    }
}

fn size_bucket(len: usize) -> &'static str {
    match len {
        0 => "0",
        1 => "1",
        _ => ">1",
    }
}

fn project_field_shape(
    types: &TypeTable,
    heap: &Heap,
    ty: u32,
    val: &Value,
    depth: u32,
) -> Option<String> {
    if depth > 4 {
        return None;
    }
    let td = types.get(ty);
    match td.kind {
        TypeKind::Bool => Some(if val.as_bool() { "true" } else { "false" }.to_string()),
        TypeKind::Choice if td.cases.len() == 1 => {
            let inner = project_struct_choice_shape(types, heap, ty, val, depth + 1);
            if inner.is_empty() { None } else { Some(inner) }
        }
        TypeKind::Choice => {
            let tag = val.as_tag();
            let case_def = td.cases.get(tag as usize)?;
            if case_def.fields.is_empty() {
                return Some(case_def.name.clone());
            }
            let mut items = Vec::with_capacity(case_def.fields.len());
            for (i, f) in case_def.fields.iter().enumerate() {
                let fv = heap.extract_case_field(types, ty, val, tag, i as u32);
                if let Some(shape) = project_field_shape(types, heap, f.ty, &fv, depth + 1) {
                    if let Some(ref fname) = f.name {
                        items.push(format!("{fname}={shape}"));
                    } else {
                        items.push(shape);
                    }
                }
            }
            if items.is_empty() {
                Some(case_def.name.clone())
            } else {
                Some(format!("{}({})", case_def.name, items.join(",")))
            }
        }
        TypeKind::List => {
            let Value::Ref(r) = val else {
                return None;
            };
            let HeapObj::List(list) = r.obj() else {
                return None;
            };
            let mut desc = size_bucket(list.len()).to_string();
            if !list.is_empty()
                && let Some(&elem_ty) = td.parameters.first()
            {
                let mut tags = BTreeSet::new();
                for item in list.iter().take(16) {
                    collect_enum_tags(types, heap, elem_ty, item, 0, &mut tags);
                }
                if !tags.is_empty() {
                    let joined: Vec<&str> = tags.iter().map(String::as_str).collect();
                    let _ = write!(desc, "[{}]", joined.join(","));
                }
            }
            Some(desc)
        }
        TypeKind::Set => {
            let Value::Ref(r) = val else {
                return None;
            };
            let HeapObj::Set(set) = r.obj() else {
                return None;
            };
            let mut desc = size_bucket(set.len()).to_string();
            if !set.is_empty()
                && let Some(&elem_ty) = td.parameters.first()
            {
                let mut tags = BTreeSet::new();
                for item in set.iter().take(16) {
                    collect_enum_tags(types, heap, elem_ty, item, 0, &mut tags);
                }
                if !tags.is_empty() {
                    let joined: Vec<&str> = tags.iter().map(String::as_str).collect();
                    let _ = write!(desc, "[{}]", joined.join(","));
                }
            }
            Some(desc)
        }
        TypeKind::Map => {
            let Value::Ref(r) = val else {
                return None;
            };
            let HeapObj::Map(map) = r.obj() else {
                return None;
            };
            let mut desc = size_bucket(map.len()).to_string();
            if !map.is_empty() && td.parameters.len() == 2 {
                let mut tags = BTreeSet::new();
                for (_, v) in map.iter().take(16) {
                    collect_enum_tags(types, heap, td.parameters[1], v, 0, &mut tags);
                }
                if !tags.is_empty() {
                    let joined: Vec<&str> = tags.iter().map(String::as_str).collect();
                    let _ = write!(desc, "[{}]", joined.join(","));
                }
            }
            Some(desc)
        }
        TypeKind::Tuple => {
            let Value::Ref(r) = val else {
                return None;
            };
            let HeapObj::Tuple { fields, .. } = r.obj() else {
                return None;
            };
            let mut items = Vec::with_capacity(fields.len());
            for (&pty, fv) in td.parameters.iter().zip(fields.iter()) {
                items.push((None, pty, fv.clone()));
            }
            let inner = project_named_fields(types, heap, &items, depth + 1);
            if inner.is_empty() { None } else { Some(inner) }
        }
        TypeKind::Record => {
            let inner = project_record_shape(types, heap, ty, val, depth + 1);
            if inner.is_empty() { None } else { Some(inner) }
        }
        _ => None,
    }
}

fn project_named_fields(
    types: &TypeTable,
    heap: &Heap,
    fields: &[(Option<&str>, u32, Value)],
    depth: u32,
) -> String {
    let mut parts = Vec::new();
    for (idx, (fname, fty, fv)) in fields.iter().enumerate() {
        if let Some(shape) = project_field_shape(types, heap, *fty, fv, depth) {
            let name = fname.unwrap_or("");
            if name.is_empty() {
                parts.push(format!("f{idx}={shape}"));
            } else {
                parts.push(format!("{name}={shape}"));
            }
        }
    }
    if parts.is_empty() {
        for (idx, (fname, fty, fv)) in fields.iter().enumerate() {
            let name = fname.unwrap_or("");
            let bucket = match types.get(*fty).kind {
                TypeKind::Int => {
                    let n = fv.as_int();
                    if n < 0 {
                        "<0"
                    } else if n == 0 {
                        "0"
                    } else {
                        ">0"
                    }
                }
                TypeKind::Text => {
                    if fv.as_text().is_empty() {
                        "empty"
                    } else {
                        "nonempty"
                    }
                }
                _ => continue,
            };
            if name.is_empty() {
                parts.push(format!("f{idx}={bucket}"));
            } else {
                parts.push(format!("{name}={bucket}"));
            }
        }
    }
    parts.join(" ")
}

fn project_struct_choice_shape(
    types: &TypeTable,
    heap: &Heap,
    ty: u32,
    val: &Value,
    depth: u32,
) -> String {
    let td = types.get(ty);
    let Some(case_def) = td.cases.first() else {
        return String::new();
    };
    let mut items = Vec::with_capacity(case_def.fields.len());
    for (i, f) in case_def.fields.iter().enumerate() {
        let fv = heap.extract_case_field(types, ty, val, 0, i as u32);
        items.push((f.name.as_deref(), f.ty, fv));
    }
    project_named_fields(types, heap, &items, depth)
}

fn project_record_shape(
    types: &TypeTable,
    heap: &Heap,
    ty: u32,
    val: &Value,
    depth: u32,
) -> String {
    let td = types.get(ty);
    let Value::Ref(r) = val else {
        return String::new();
    };
    let HeapObj::Record { fields, .. } = r.obj() else {
        return String::new();
    };
    let mut items = Vec::with_capacity(td.fields.len());
    for (f, fv) in td.fields.iter().zip(fields.iter()) {
        items.push((f.name.as_deref(), f.ty, fv.clone()));
    }
    project_named_fields(types, heap, &items, depth)
}

pub(super) fn structural_projection(
    types: &TypeTable,
    heap: &Heap,
    ty: u32,
    val: &Value,
) -> String {
    let td = types.get(ty);
    let raw = match td.kind {
        TypeKind::Record => project_record_shape(types, heap, ty, val, 0),
        TypeKind::Choice if td.cases.len() == 1 => {
            project_struct_choice_shape(types, heap, ty, val, 0)
        }
        TypeKind::Int => {
            let n = val.as_int();
            if n < 0 {
                "<0".to_string()
            } else if n == 0 {
                "0".to_string()
            } else {
                ">0".to_string()
            }
        }
        TypeKind::Text => {
            if val.as_text().is_empty() {
                "empty".to_string()
            } else {
                "nonempty".to_string()
            }
        }
        _ => project_field_shape(types, heap, ty, val, 0).unwrap_or_else(|| "state".to_string()),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "state".to_string()
    } else {
        sanitize_label(trimmed)
    }
}

pub(super) fn sanitize_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(96));
    for ch in raw.chars() {
        let mapped = match ch {
            '"' | '\n' | '\r' | '\t' | '\\' | ';' | '#' => ' ',
            ':' => '=',
            '%' => 'p',
            '{' => '(',
            '}' => ')',
            c if c.is_control() => continue,
            c => c,
        };
        if out.len() + mapped.len_utf8() > 96 {
            break;
        }
        out.push(mapped);
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "state".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(super) fn label_state_val(
    image: &Image,
    limits: Limits,
    heap: &Heap,
    state_ty: u32,
    state_val: &Value,
    state_bytes: &[u8],
    view_fn: Option<u32>,
) -> Result<String, String> {
    let file = image.file();
    let Some(vfn) = view_fn else {
        return Ok(structural_projection(
            &file.types,
            heap,
            state_ty,
            state_val,
        ));
    };
    let mut proc = Process::new(image, limits, HostContext::stdio(Vec::new(), Vec::new()));
    let decoded = decode_value(proc.heap(), &file.types, state_ty, state_bytes)
        .map_err(|_| "actor state could not be decoded for projection".to_string())?;
    let mut remaining = MO_LIMIT_SERVICE_WORK + 1;
    let mut keep = || {
        if remaining == 0 {
            return false;
        }
        remaining -= 1;
        true
    };
    match proc.call_controlled(vfn, vec![decoded], Some(&mut keep), None) {
        ControlledOutcome::Returned(val) => Ok(sanitize_label(val.as_text())),
        ControlledOutcome::Cancelled => Err("--view function exceeded work budget".to_string()),
        ControlledOutcome::Failed(d) | ControlledOutcome::Stopped(d) => {
            Err(format!("--view function failed: {}", d.reason))
        }
    }
}

pub(super) fn register_proj_label(
    label: &str,
    label_to_id: &mut BTreeMap<String, String>,
    proj_nodes: &mut Vec<StatechartNode>,
) -> String {
    if let Some(existing) = label_to_id.get(label) {
        for node in proj_nodes.iter_mut() {
            if node.id == *existing {
                node.concrete_count += 1;
                break;
            }
        }
        return existing.clone();
    }
    let id = format!("S{}", proj_nodes.len());
    label_to_id.insert(label.to_string(), id.clone());
    proj_nodes.push(StatechartNode {
        id: id.clone(),
        label: label.to_string(),
        concrete_count: 1,
        violated: false,
    });
    id
}

pub(super) fn render_mermaid(
    nodes: &[StatechartNode],
    edges: &[StatechartEdge],
    has_violation: bool,
) -> String {
    let mut out = String::from("stateDiagram-v2\n");
    if let Some(first) = nodes.first() {
        let _ = writeln!(out, "    [*] --> {}", first.id);
    }
    for node in nodes {
        let _ = writeln!(out, "    state \"{}\" as {}", node.label, node.id);
    }
    for edge in edges {
        let _ = writeln!(out, "    {} --> {} : {}", edge.from, edge.to, edge.label);
    }
    if has_violation {
        out.push_str("    classDef violated fill:#f8d7da,stroke:#dc3545,stroke-width:2px\n");
        for node in nodes {
            if node.violated {
                let _ = writeln!(out, "    class {} violated", node.id);
            }
        }
    }
    out
}
