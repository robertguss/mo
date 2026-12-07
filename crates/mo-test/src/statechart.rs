use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;

use mo_base::{DiagBag, SourceMap};
use mo_bytecode::types::TypeTable;
use mo_bytecode::{BytecodeFile, CaseShape, TypeKind};
use mo_check::{CheckedProgram, ServiceReply, check_statechart_view_entry};
use mo_codegen::compile_services;
use mo_core::check_program_services;
use mo_def::limits::{
    MO_LIMIT_SAVED_DEPTH, MO_LIMIT_SERVICE_WORK, MO_LIMIT_STATECHART_DEPTH,
    MO_LIMIT_STATECHART_INPUTS_PER_CALL, MO_LIMIT_STATECHART_MAX_DEPTH,
    MO_LIMIT_STATECHART_MAX_STATES, MO_LIMIT_STATECHART_STATES,
};
use mo_heap::print::{format_time, value_print_bounded};
use mo_heap::saved::{decode_value, encode_value};
use mo_heap::{Heap, HeapObj, Value};
use mo_host::HostContext;
use mo_lower::{LowerOptions, lower_with_options};
use mo_vm::{ControlledOutcome, Image, Limits, Outcome, Process};

use crate::inputs::{InputLimits, InputResult, Inputs};
use crate::recovery::RECOVERY_EPOCH;
use crate::service_tests::service_function;

#[derive(Debug, Clone)]
pub struct StatechartOptions<'a> {
    pub actor: Option<&'a str>,
    pub view: Option<&'a str>,
    pub max_states: u32,
    pub max_depth: u32,
    pub allow_violations: bool,
    pub limits: Limits,
}

impl Default for StatechartOptions<'_> {
    fn default() -> Self {
        Self {
            actor: None,
            view: None,
            max_states: MO_LIMIT_STATECHART_STATES as u32,
            max_depth: MO_LIMIT_STATECHART_DEPTH as u32,
            allow_violations: false,
            limits: Limits::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatechartStep {
    pub is_timer: bool,
    pub name: String,
    pub args_display: Vec<String>,
    pub args_mo: Vec<String>,
    pub param_names: Vec<String>,
    pub duration_us: i64,
    pub now_us: i64,
    pub reply_display: Option<String>,
    pub handler_failed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatechartViolation {
    pub kind: String,
    pub promise_name: Option<String>,
    pub condition_line: u32,
    pub condition_text: Option<String>,
    pub detail: String,
    pub violated_node: String,
    pub trace: Vec<StatechartStep>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatechartNode {
    pub id: String,
    pub label: String,
    pub concrete_count: usize,
    pub violated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatechartEdge {
    pub from: String,
    pub to: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatechartReport {
    pub actor_name: String,
    pub module_name: String,
    pub is_durable: bool,
    pub concrete_states: usize,
    pub projected_states: usize,
    pub transitions: usize,
    pub max_depth_reached: u32,
    pub truncated: bool,
    pub nodes: Vec<StatechartNode>,
    pub edges: Vec<StatechartEdge>,
    pub violation: Option<StatechartViolation>,
    pub representative_trace: Vec<StatechartStep>,
    pub mermaid: String,
}

struct CompiledJudge {
    function: u32,
    tool: Option<u32>,
    name: String,
    conditions: Vec<String>,
}

struct ConcreteNode {
    bytes: Vec<u8>,
    now_us: i64,
    depth: u32,
    label: String,
    parent: Option<(usize, StatechartStep)>,
}

struct HarvestedScalars {
    ints: Vec<i64>,
    texts: Vec<String>,
    future_times: Vec<i64>,
}

enum HandlerEval {
    Ok {
        after_state: Value,
        reply_cell: Value,
        reply_display: String,
    },
    Defect(String),
    WorkLimit,
}

fn select_actor(
    program: &CheckedProgram,
    requested: Option<&str>,
) -> Result<(usize, String, String, bool), String> {
    if program.services.is_empty() {
        return Err("no actor or durable actor found in FILE".to_string());
    }
    let describe = |idx: usize| -> (String, String, bool) {
        let svc = &program.services[idx];
        let mod_name = program.modules.module(svc.module).name.clone();
        let actor_name = program.interfaces.symbol(svc.actor_symbol).name.clone();
        (mod_name, actor_name, svc.is_durable)
    };
    if let Some(want) = requested {
        let mut matches = Vec::new();
        for idx in 0..program.services.len() {
            let (mod_name, actor_name, is_durable) = describe(idx);
            let qualified = format!("{mod_name}.{actor_name}");
            if want == actor_name || want == qualified {
                matches.push((idx, mod_name, actor_name, is_durable));
            }
        }
        return match matches.len() {
            0 => {
                let names: Vec<String> =
                    (0..program.services.len()).map(|i| describe(i).1).collect();
                Err(format!(
                    "no actor named `{want}` (available: {})",
                    names.join(", ")
                ))
            }
            1 => Ok(matches.remove(0)),
            _ => Err(format!(
                "actor name `{want}` is ambiguous; qualify as Module.Actor"
            )),
        };
    }
    if program.services.len() == 1 {
        let (m, a, d) = describe(0);
        return Ok((0, m, a, d));
    }
    let entry_indices: Vec<usize> = program
        .services
        .iter()
        .enumerate()
        .filter_map(|(i, s)| (s.module.0 == 0).then_some(i))
        .collect();
    if entry_indices.len() == 1 {
        let idx = entry_indices[0];
        let (m, a, d) = describe(idx);
        return Ok((idx, m, a, d));
    }
    let names: Vec<String> = (0..program.services.len())
        .map(|i| {
            let (m, a, _) = describe(i);
            format!("{m}.{a}")
        })
        .collect();
    Err(format!(
        "multiple actors found; select one with --actor NAME (available: {})",
        names.join(", ")
    ))
}

fn collect_judges(
    program: &CheckedProgram,
    file: &BytecodeFile,
    service_idx: usize,
) -> Result<Vec<CompiledJudge>, String> {
    let checked_svc = &program.services[service_idx];
    let mod_name = &program.modules.module(checked_svc.module).name;
    let mut judges = Vec::with_capacity(checked_svc.promises.len());
    for promise in &checked_svc.promises {
        let Some(fn_idx) = service_function(file, mod_name, promise.spec.number, None) else {
            return Err("actor promise could not be bound to compiled bytecode".to_string());
        };
        let label = match promise.tool {
            None => format!("promise #{}", promise.spec.number),
            Some(tool_idx) => {
                let tool_name = file
                    .services
                    .get(service_idx)
                    .and_then(|s| s.tools.get(tool_idx as usize))
                    .map_or("call", |t| file.string(t.name));
                format!("promise on {tool_name}")
            }
        };
        let conditions = promise
            .spec
            .conditions
            .iter()
            .map(|c| String::from_utf8_lossy(&c.text.bytes).trim().to_string())
            .collect();
        judges.push(CompiledJudge {
            function: fn_idx,
            tool: promise.tool,
            name: label,
            conditions,
        });
    }
    Ok(judges)
}

fn harvest_scalars(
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
            td.cases.get(tag as usize).map(|c| c.name.clone())
        }
        TypeKind::List => {
            if let Value::Ref(r) = val
                && let HeapObj::List(list) = r.obj()
            {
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
            } else {
                None
            }
        }
        TypeKind::Set => {
            if let Value::Ref(r) = val
                && let HeapObj::Set(set) = r.obj()
            {
                Some(size_bucket(set.len()).to_string())
            } else {
                None
            }
        }
        TypeKind::Map => {
            if let Value::Ref(r) = val
                && let HeapObj::Map(map) = r.obj()
            {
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
            } else {
                None
            }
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

fn structural_projection(types: &TypeTable, heap: &Heap, ty: u32, val: &Value) -> String {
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
        _ => project_field_shape(types, heap, ty, val, 0).unwrap_or_else(|| "state".to_string()),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "state".to_string()
    } else {
        sanitize_label(trimmed)
    }
}

fn sanitize_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(96));
    for ch in raw.chars() {
        if out.len() >= 96 {
            break;
        }
        match ch {
            '"' | '\n' | '\r' | '\t' => out.push(' '),
            ':' => out.push('='),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "state".to_string()
    } else {
        trimmed.to_string()
    }
}

fn label_state(
    image: &Image,
    limits: Limits,
    state_ty: u32,
    state_bytes: &[u8],
    view_fn: Option<u32>,
) -> Result<String, String> {
    let file = image.file();
    let mut proc = Process::new(image, limits, HostContext::stdio(Vec::new(), Vec::new()));
    let state_val = decode_value(proc.heap(), &file.types, state_ty, state_bytes)
        .map_err(|_| "actor state could not be decoded for projection".to_string())?;
    let Some(vfn) = view_fn else {
        return Ok(structural_projection(
            &file.types,
            proc.heap(),
            state_ty,
            &state_val,
        ));
    };
    let mut remaining = MO_LIMIT_SERVICE_WORK + 1;
    let mut keep = || {
        if remaining == 0 {
            return false;
        }
        remaining -= 1;
        true
    };
    match proc.call_controlled(vfn, vec![state_val], Some(&mut keep), None) {
        ControlledOutcome::Returned(val) => Ok(sanitize_label(val.as_text())),
        ControlledOutcome::Cancelled => Err("--view function exceeded work budget".to_string()),
        ControlledOutcome::Failed(d) | ControlledOutcome::Stopped(d) => {
            Err(format!("--view function failed: {}", d.reason))
        }
    }
}

fn small_values_for_type(
    types: &TypeTable,
    heap: &Heap,
    ty: u32,
    scalars: &HarvestedScalars,
) -> Option<Vec<Value>> {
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
            Some(out)
        }
        TypeKind::Choice => {
            let mut out = Vec::new();
            for (tag, case_def) in td.cases.iter().enumerate() {
                if case_def.fields.is_empty()
                    && let Ok(v) = heap.make_case(types, ty, tag as u32, Vec::new())
                {
                    out.push(v);
                }
            }
            if out.is_empty() { None } else { Some(out) }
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
        if encode_value(types, ty, v, &mut key).is_err() {
            return;
        }
    }
    if seen_keys.insert(key) {
        results.push(tuple);
    }
}

fn generate_tool_candidates(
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
        .map(|&ty| small_values_for_type(&file.types, heap, ty, scalars))
        .collect();
    if let Some(domains) = per_arg {
        if arg_types.len() == 2
            && file.types.get(arg_types[0]).kind == TypeKind::Int
            && file.types.get(arg_types[1]).kind == TypeKind::Int
        {
            for &a in &scalars.ints {
                for &b in &scalars.ints {
                    if a >= 0 && b >= 0 && results.len() < cap / 2 {
                        push_unique_candidate(
                            &file.types,
                            arg_types,
                            cap,
                            vec![Value::Int(a), Value::Int(b)],
                            &mut seen_keys,
                            &mut results,
                        );
                    }
                }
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
            push_unique_candidate(
                &file.types,
                arg_types,
                cap,
                tuple,
                &mut seen_keys,
                &mut results,
            );
            let mut pos = domains.len();
            while pos > 0 {
                pos -= 1;
                idx[pos] += 1;
                if idx[pos] < domains[pos].len() {
                    break;
                }
                idx[pos] = 0;
                if pos == 0 {
                    pos = usize::MAX;
                    break;
                }
            }
            if pos == usize::MAX {
                break;
            }
        }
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

fn eval_call_handler(
    proc: &mut Process<'_>,
    file: &BytecodeFile,
    handler_fn: u32,
    reply_kind: ServiceReply,
    reply_ty_override: Option<u32>,
    args: Vec<Value>,
) -> HandlerEval {
    let mut remaining = MO_LIMIT_SERVICE_WORK + 1;
    let mut keep = || {
        if remaining == 0 {
            return false;
        }
        remaining -= 1;
        true
    };
    let before_state = args[0].clone();
    let hres_ty = file.functions[handler_fn as usize].result_type;
    match proc.call_controlled(handler_fn, args, Some(&mut keep), None) {
        ControlledOutcome::Returned(res) => match reply_kind {
            ServiceReply::ReadOnly => {
                let disp = value_print_bounded(&file.types, hres_ty, &res, true, 128)
                    .unwrap_or_else(|| "<value>".to_string());
                HandlerEval::Ok {
                    after_state: before_state,
                    reply_cell: res,
                    reply_display: disp,
                }
            }
            ServiceReply::Update => {
                let after = proc.heap().extract_field(&res, 0);
                let reply = proc.heap().extract_field(&res, 1);
                let rty = file.types.get(hres_ty).parameters[1];
                let disp = value_print_bounded(&file.types, rty, &reply, true, 128)
                    .unwrap_or_else(|| "<value>".to_string());
                HandlerEval::Ok {
                    after_state: after,
                    reply_cell: reply,
                    reply_display: disp,
                }
            }
            ServiceReply::ResultUpdate => {
                let tag = res.as_tag();
                let inner = match file.types.case_shape(hres_ty, tag) {
                    CaseShape::Empty => Value::Unit,
                    CaseShape::Inline | CaseShape::Ref | CaseShape::Boxed => proc
                        .heap()
                        .extract_case_field(&file.types, hres_ty, &res, tag, 0),
                };
                let (after, payload_val, payload_ty) = if tag == 0 {
                    let ok_tup_ty = file.types.get(hres_ty).cases[0].fields[0].ty;
                    let after = proc.heap().extract_field(&inner, 0);
                    let rep = proc.heap().extract_field(&inner, 1);
                    let rty = file.types.get(ok_tup_ty).parameters[1];
                    (after, rep, rty)
                } else {
                    let err_ty = file.types.get(hres_ty).cases[1].fields[0].ty;
                    (before_state, inner, err_ty)
                };
                let inner_disp =
                    value_print_bounded(&file.types, payload_ty, &payload_val, true, 120)
                        .unwrap_or_else(|| "<value>".to_string());
                let disp = if tag == 0 {
                    format!("Ok({inner_disp})")
                } else {
                    format!("Error({inner_disp})")
                };
                let reply_cell = if let Some(target_ty) = reply_ty_override {
                    match proc
                        .heap()
                        .make_case(&file.types, target_ty, tag, vec![payload_val])
                    {
                        Ok(v) => v,
                        Err(_) => {
                            return HandlerEval::Defect("out of memory building reply".to_string());
                        }
                    }
                } else {
                    payload_val
                };
                HandlerEval::Ok {
                    after_state: after,
                    reply_cell,
                    reply_display: disp,
                }
            }
        },
        ControlledOutcome::Cancelled => HandlerEval::WorkLimit,
        ControlledOutcome::Failed(d) | ControlledOutcome::Stopped(d) => {
            HandlerEval::Defect(d.reason)
        }
    }
}

struct StepJudgeInput<'a> {
    tool_idx: Option<u32>,
    before_state: &'a Value,
    after_state: &'a Value,
    now_us: i64,
    tool_args: &'a [Value],
    reply_cell: Option<&'a Value>,
}

fn check_judges_for_step(
    proc: &mut Process<'_>,
    judges: &[CompiledJudge],
    input: &StepJudgeInput<'_>,
) -> Option<(String, u32, Option<String>, String)> {
    for judge in judges {
        let applies = match judge.tool {
            None => true,
            Some(t) => input.tool_idx == Some(t) && input.reply_cell.is_some(),
        };
        if !applies {
            continue;
        }
        let mut call_args = Vec::with_capacity(3 + input.tool_args.len() + 1);
        call_args.push(input.before_state.clone());
        call_args.push(input.after_state.clone());
        call_args.push(Value::Time(input.now_us));
        if judge.tool.is_some() {
            call_args.extend(input.tool_args.iter().cloned());
            if let Some(rc) = input.reply_cell {
                call_args.push(rc.clone());
            }
        }
        let mut remaining = MO_LIMIT_SERVICE_WORK + 1;
        let mut keep = || {
            if remaining == 0 {
                return false;
            }
            remaining -= 1;
            true
        };
        match proc.call_controlled(judge.function, call_args, Some(&mut keep), None) {
            ControlledOutcome::Returned(val) => {
                let ans = val.as_int();
                if ans > 0 {
                    let cond_idx = ans as u32;
                    let cond_text = judge.conditions.get((cond_idx - 1) as usize).cloned();
                    let detail = match &cond_text {
                        Some(t) => format!("{} failed: {t}", judge.name),
                        None => format!("{} failed at condition {cond_idx}", judge.name),
                    };
                    return Some((judge.name.clone(), cond_idx, cond_text, detail));
                }
            }
            ControlledOutcome::Cancelled => {
                return Some((
                    judge.name.clone(),
                    0,
                    None,
                    format!("{} exceeded work limit", judge.name),
                ));
            }
            ControlledOutcome::Failed(d) | ControlledOutcome::Stopped(d) => {
                return Some((
                    judge.name.clone(),
                    0,
                    None,
                    format!("{} stopped: {}", judge.name, d.reason),
                ));
            }
        }
    }
    None
}

fn format_mo_literal(types: &TypeTable, heap: &Heap, ty: u32, val: &Value) -> String {
    let td = types.get(ty);
    match td.kind {
        TypeKind::Unit => "Unit".to_string(),
        TypeKind::Bool => if val.as_bool() { "true" } else { "false" }.to_string(),
        TypeKind::Int => {
            let n = val.as_int();
            if n == i64::MIN {
                "(-9223372036854775807 - 1)".to_string()
            } else {
                n.to_string()
            }
        }
        TypeKind::Text => {
            let mut out = String::from("\"");
            for ch in val.as_text().chars() {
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
        TypeKind::Time => {
            let mut ts = String::new();
            format_time(&mut ts, val.as_time());
            format!("(Time.parse(\"{ts}\") or stop \"time\")")
        }
        TypeKind::Duration => format_mo_duration(val.as_duration()),
        TypeKind::Choice => {
            let tag = val.as_tag();
            if let Some(case_def) = td.cases.get(tag as usize) {
                if case_def.fields.is_empty() {
                    return case_def.name.clone();
                }
                let mut parts = Vec::with_capacity(case_def.fields.len());
                for (i, field) in case_def.fields.iter().enumerate() {
                    let fv = heap.extract_case_field(types, ty, val, tag, i as u32);
                    let lit = format_mo_literal(types, heap, field.ty, &fv);
                    if case_def.unnamed {
                        parts.push(lit);
                    } else if let Some(ref fname) = field.name {
                        parts.push(format!("{fname}: {lit}"));
                    } else {
                        parts.push(lit);
                    }
                }
                return format!("{}({})", case_def.name, parts.join(", "));
            }
            value_print_bounded(types, ty, val, true, 256).unwrap_or_else(|| "Unit".to_string())
        }
        _ => value_print_bounded(types, ty, val, true, 256).unwrap_or_else(|| "Unit".to_string()),
    }
}

fn format_mo_duration(us: i64) -> String {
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

fn reconstruct_trace(
    nodes: &[ConcreteNode],
    mut idx: usize,
    final_step: Option<StatechartStep>,
) -> Vec<StatechartStep> {
    let mut rev = Vec::new();
    if let Some(step) = final_step {
        rev.push(step);
    }
    while let Some((parent_idx, ref step)) = nodes[idx].parent {
        rev.push(step.clone());
        idx = parent_idx;
    }
    rev.reverse();
    rev
}

fn register_proj_label(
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

fn render_mermaid(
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

pub fn explore_statechart(
    program: &mut CheckedProgram,
    sources: &SourceMap,
    opts: &StatechartOptions<'_>,
) -> Result<StatechartReport, String> {
    if opts.max_states == 0 || u64::from(opts.max_states) > MO_LIMIT_STATECHART_MAX_STATES {
        return Err(format!(
            "--max-states must be between 1 and {MO_LIMIT_STATECHART_MAX_STATES}"
        ));
    }
    if opts.max_depth == 0 || u64::from(opts.max_depth) > MO_LIMIT_STATECHART_MAX_DEPTH {
        return Err(format!(
            "--max-depth must be between 1 and {MO_LIMIT_STATECHART_MAX_DEPTH}"
        ));
    }
    let (service_idx, module_name, actor_name, is_durable) = select_actor(program, opts.actor)?;
    let mut diags = DiagBag::default();
    let view_checked = match opts.view {
        Some(view_name) => Some(check_statechart_view_entry(
            program,
            service_idx,
            view_name.as_bytes(),
            &mut diags,
        )?),
        None => None,
    };

    let lower_opts = LowerOptions {
        promise_vacuity: false,
        collect_promises: true,
        include_services: true,
        query: view_checked,
        ..LowerOptions::default()
    };
    let Some(lowered) = lower_with_options(program, Some(sources), &lower_opts, &mut diags) else {
        return Err("actor program could not be lowered for statechart".to_string());
    };
    if diags.has_any() {
        return Err("actor program failed lowering for statechart".to_string());
    }
    let svcs = (!lowered.services.items.is_empty()).then_some(&lowered.services);
    if !check_program_services(&lowered.arena, &lowered.program, svcs, &mut diags) {
        return Err("lowered Core check failed for statechart".to_string());
    }
    let Some(wire) = compile_services(&lowered.arena, &lowered.program, svcs, &mut diags) else {
        return Err("bytecode compilation failed for statechart".to_string());
    };
    let bc = mo_bytecode::load(&wire).map_err(|e| format!("bytecode load failed: {e}"))?;
    let image = Image::init(bc, opts.limits)
        .map_err(|boxed| format!("actor program init failed: {}", boxed.1.reason))?;

    let file = image.file();
    if service_idx >= file.services.len() {
        return Err("selected actor missing from compiled bytecode".to_string());
    }
    let svc = &file.services[service_idx];
    let checked_svc = &program.services[service_idx];
    let judges = collect_judges(program, file, service_idx)?;
    let view_fn = lowered.query_index;

    let mut init_proc = Process::new(
        &image,
        opts.limits,
        HostContext::stdio(Vec::new(), Vec::new()),
    );
    let init_state = match init_proc.call(svc.start, Vec::new()) {
        Outcome::Returned(v) => v,
        Outcome::Failed(d) | Outcome::Stopped(d) => {
            return Err(format!("actor initial state failed: {}", d.reason));
        }
    };
    let mut init_bytes = Vec::new();
    encode_value(&file.types, svc.state_type, &init_state, &mut init_bytes).map_err(|e| {
        format!(
            "initial actor state cannot be encoded: {}",
            e.refusal_message()
        )
    })?;
    let init_label = label_state(&image, opts.limits, svc.state_type, &init_bytes, view_fn)?;

    let mut timer_intervals = Vec::with_capacity(svc.timers.len());
    for timer in &svc.timers {
        let mut tproc = Process::new(
            &image,
            opts.limits,
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let dur = match tproc.call(timer.interval, Vec::new()) {
            Outcome::Returned(v) => v.as_duration(),
            Outcome::Failed(d) | Outcome::Stopped(d) => {
                return Err(format!("actor timer interval failed: {}", d.reason));
            }
        };
        if dur <= 0 {
            return Err("actor timer interval must be positive".to_string());
        }
        timer_intervals.push(dur);
    }

    let mut concrete_nodes: Vec<ConcreteNode> = vec![ConcreteNode {
        bytes: init_bytes.clone(),
        now_us: RECOVERY_EPOCH,
        depth: 0,
        label: init_label.clone(),
        parent: None,
    }];
    let mut seen_states: HashMap<Vec<u8>, usize> = HashMap::new();
    seen_states.insert(init_bytes, 0);

    let mut label_to_id: BTreeMap<String, String> = BTreeMap::new();
    let mut proj_nodes: Vec<StatechartNode> = Vec::new();
    let _ = register_proj_label(&init_label, &mut label_to_id, &mut proj_nodes);

    let mut edge_set: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut queue: VecDeque<usize> = VecDeque::new();
    queue.push_back(0);

    let mut transitions = 0usize;
    let mut max_depth_reached = 0u32;
    let mut truncated = false;
    let mut violation: Option<StatechartViolation> = None;

    let tool_reply_types: Vec<Option<u32>> = svc
        .tools
        .iter()
        .enumerate()
        .map(|(t_idx, _)| {
            judges
                .iter()
                .find(|j| j.tool == Some(t_idx as u32))
                .and_then(|j| file.functions[j.function as usize].parameters.last())
                .map(|p| p.ty)
        })
        .collect();

    'bfs: while let Some(cur_idx) = queue.pop_front() {
        let cur_depth = concrete_nodes[cur_idx].depth;
        if cur_depth > max_depth_reached {
            max_depth_reached = cur_depth;
        }
        if cur_depth >= opts.max_depth {
            truncated = true;
            continue;
        }
        let cur_bytes = concrete_nodes[cur_idx].bytes.clone();
        let cur_now = concrete_nodes[cur_idx].now_us;
        let cur_label = concrete_nodes[cur_idx].label.clone();
        let cur_proj_id = label_to_id
            .get(&cur_label)
            .cloned()
            .unwrap_or_else(|| "S0".to_string());

        let harvest_proc = Process::new(
            &image,
            opts.limits,
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let mut scalars = HarvestedScalars {
            ints: Vec::new(),
            texts: Vec::new(),
            future_times: Vec::new(),
        };
        if let Ok(cur_val) =
            decode_value(harvest_proc.heap(), &file.types, svc.state_type, &cur_bytes)
        {
            harvest_scalars(
                &file.types,
                harvest_proc.heap(),
                svc.state_type,
                &cur_val,
                cur_now,
                0,
                &mut scalars,
            );
        }

        for (t_idx, tool) in svc.tools.iter().enumerate() {
            let tool_name = file.string(tool.name);
            if tool_name.starts_with('%') {
                continue;
            }
            let reply_kind = checked_svc.tools[t_idx].reply;
            let param_names: Vec<String> = tool
                .argument_names
                .iter()
                .map(|&n| file.string(n).to_string())
                .collect();
            let gen_proc = Process::new(
                &image,
                opts.limits,
                HostContext::stdio(Vec::new(), Vec::new()),
            );
            let candidates = generate_tool_candidates(
                file,
                gen_proc.heap(),
                tool_name,
                &tool.argument_types,
                &scalars,
            );

            for cand_args in candidates {
                let mut encoded_args: Vec<Vec<u8>> = Vec::with_capacity(cand_args.len());
                let mut args_display = Vec::with_capacity(cand_args.len());
                let mut args_mo = Vec::with_capacity(cand_args.len());
                let mut encode_ok = true;
                for (&aty, aval) in tool.argument_types.iter().zip(cand_args.iter()) {
                    let mut buf = Vec::new();
                    if encode_value(&file.types, aty, aval, &mut buf).is_err() {
                        encode_ok = false;
                        break;
                    }
                    encoded_args.push(buf);
                    args_display.push(
                        value_print_bounded(&file.types, aty, aval, true, 64)
                            .unwrap_or_else(|| "?".to_string()),
                    );
                    args_mo.push(format_mo_literal(&file.types, gen_proc.heap(), aty, aval));
                }
                if !encode_ok {
                    continue;
                }

                let mut step_proc = Process::new(
                    &image,
                    opts.limits,
                    HostContext::stdio(Vec::new(), Vec::new()),
                );
                let Ok(before_val) =
                    decode_value(step_proc.heap(), &file.types, svc.state_type, &cur_bytes)
                else {
                    continue;
                };
                let mut decoded_tool_args = Vec::with_capacity(encoded_args.len());
                let mut decode_ok = true;
                for (&aty, raw) in tool.argument_types.iter().zip(encoded_args.iter()) {
                    match decode_value(step_proc.heap(), &file.types, aty, raw) {
                        Ok(v) => decoded_tool_args.push(v),
                        Err(_) => {
                            decode_ok = false;
                            break;
                        }
                    }
                }
                if !decode_ok {
                    continue;
                }

                let mut call_args = Vec::with_capacity(2 + decoded_tool_args.len());
                call_args.push(before_val.clone());
                call_args.push(Value::Time(cur_now));
                call_args.extend(decoded_tool_args.iter().cloned());

                transitions += 1;
                let eval = eval_call_handler(
                    &mut step_proc,
                    file,
                    tool.function,
                    reply_kind,
                    tool_reply_types[t_idx],
                    call_args,
                );
                match eval {
                    HandlerEval::Defect(reason) => {
                        let step = StatechartStep {
                            is_timer: false,
                            name: tool_name.to_string(),
                            args_display,
                            args_mo,
                            param_names: param_names.clone(),
                            duration_us: 0,
                            now_us: cur_now,
                            reply_display: None,
                            handler_failed: true,
                        };
                        for node in &mut proj_nodes {
                            if node.id == cur_proj_id {
                                node.violated = true;
                            }
                        }
                        violation = Some(StatechartViolation {
                            kind: "handler_defect".to_string(),
                            promise_name: None,
                            condition_line: 0,
                            condition_text: None,
                            detail: format!("call `{tool_name}` failed: {reason}"),
                            violated_node: cur_proj_id.clone(),
                            trace: reconstruct_trace(&concrete_nodes, cur_idx, Some(step)),
                        });
                        break 'bfs;
                    }
                    HandlerEval::WorkLimit => {
                        let step = StatechartStep {
                            is_timer: false,
                            name: tool_name.to_string(),
                            args_display,
                            args_mo,
                            param_names: param_names.clone(),
                            duration_us: 0,
                            now_us: cur_now,
                            reply_display: None,
                            handler_failed: true,
                        };
                        for node in &mut proj_nodes {
                            if node.id == cur_proj_id {
                                node.violated = true;
                            }
                        }
                        violation = Some(StatechartViolation {
                            kind: "work_limit".to_string(),
                            promise_name: None,
                            condition_line: 0,
                            condition_text: None,
                            detail: format!("call `{tool_name}` exceeded work limit"),
                            violated_node: cur_proj_id.clone(),
                            trace: reconstruct_trace(&concrete_nodes, cur_idx, Some(step)),
                        });
                        break 'bfs;
                    }
                    HandlerEval::Ok {
                        after_state,
                        reply_cell,
                        reply_display,
                    } => {
                        let mut after_bytes = Vec::new();
                        if encode_value(&file.types, svc.state_type, &after_state, &mut after_bytes)
                            .is_err()
                        {
                            continue;
                        }
                        let step = StatechartStep {
                            is_timer: false,
                            name: tool_name.to_string(),
                            args_display,
                            args_mo,
                            param_names: param_names.clone(),
                            duration_us: 0,
                            now_us: cur_now,
                            reply_display: Some(reply_display),
                            handler_failed: false,
                        };
                        if let Some((pname, cline, ctext, detail)) = check_judges_for_step(
                            &mut step_proc,
                            &judges,
                            &StepJudgeInput {
                                tool_idx: Some(t_idx as u32),
                                before_state: &before_val,
                                after_state: &after_state,
                                now_us: cur_now,
                                tool_args: &decoded_tool_args,
                                reply_cell: Some(&reply_cell),
                            },
                        ) {
                            let target_label = label_state(
                                &image,
                                opts.limits,
                                svc.state_type,
                                &after_bytes,
                                view_fn,
                            )?;
                            let target_proj_id = register_proj_label(
                                &target_label,
                                &mut label_to_id,
                                &mut proj_nodes,
                            );
                            edge_set.insert((
                                cur_proj_id.clone(),
                                target_proj_id.clone(),
                                format!("{tool_name} [VIOLATED]"),
                            ));
                            for node in &mut proj_nodes {
                                if node.id == target_proj_id {
                                    node.violated = true;
                                }
                            }
                            violation = Some(StatechartViolation {
                                kind: "promise".to_string(),
                                promise_name: Some(pname),
                                condition_line: cline,
                                condition_text: ctext,
                                detail,
                                violated_node: target_proj_id,
                                trace: reconstruct_trace(&concrete_nodes, cur_idx, Some(step)),
                            });
                            break 'bfs;
                        }

                        if let Some(&existing_idx) = seen_states.get(&after_bytes) {
                            let target_label = &concrete_nodes[existing_idx].label;
                            if let Some(target_proj_id) = label_to_id.get(target_label) {
                                edge_set.insert((
                                    cur_proj_id.clone(),
                                    target_proj_id.clone(),
                                    tool_name.to_string(),
                                ));
                            }
                        } else if concrete_nodes.len() >= opts.max_states as usize {
                            truncated = true;
                        } else {
                            let target_label = label_state(
                                &image,
                                opts.limits,
                                svc.state_type,
                                &after_bytes,
                                view_fn,
                            )?;
                            let target_proj_id = register_proj_label(
                                &target_label,
                                &mut label_to_id,
                                &mut proj_nodes,
                            );
                            edge_set.insert((
                                cur_proj_id.clone(),
                                target_proj_id,
                                tool_name.to_string(),
                            ));
                            let new_idx = concrete_nodes.len();
                            seen_states.insert(after_bytes.clone(), new_idx);
                            concrete_nodes.push(ConcreteNode {
                                bytes: after_bytes,
                                now_us: cur_now,
                                depth: cur_depth + 1,
                                label: target_label,
                                parent: Some((cur_idx, step)),
                            });
                            queue.push_back(new_idx);
                        }
                    }
                }
            }
        }

        for (tm_idx, timer) in svc.timers.iter().enumerate() {
            let interval = timer_intervals[tm_idx];
            let fn_full = file.function_name(timer.function);
            let timer_name = fn_full.rsplit('.').next().unwrap_or(fn_full);
            let mut durations = vec![interval];
            for &ft in &scalars.future_times {
                let delta = ft - cur_now;
                if delta > interval {
                    let ticks = (delta + interval - 1) / interval;
                    let jumped = ticks.saturating_mul(interval);
                    if jumped > 0 && !durations.contains(&jumped) {
                        durations.push(jumped);
                    }
                }
            }

            for dur in durations {
                let next_now = cur_now.saturating_add(dur);
                let mut step_proc = Process::new(
                    &image,
                    opts.limits,
                    HostContext::stdio(Vec::new(), Vec::new()),
                );
                let Ok(before_val) =
                    decode_value(step_proc.heap(), &file.types, svc.state_type, &cur_bytes)
                else {
                    continue;
                };
                transitions += 1;
                let mut remaining = MO_LIMIT_SERVICE_WORK + 1;
                let mut keep = || {
                    if remaining == 0 {
                        return false;
                    }
                    remaining -= 1;
                    true
                };
                let step = StatechartStep {
                    is_timer: true,
                    name: timer_name.to_string(),
                    args_display: Vec::new(),
                    args_mo: Vec::new(),
                    param_names: Vec::new(),
                    duration_us: dur,
                    now_us: next_now,
                    reply_display: None,
                    handler_failed: false,
                };
                let after_state = match step_proc.call_controlled(
                    timer.function,
                    vec![before_val.clone(), Value::Time(next_now)],
                    Some(&mut keep),
                    None,
                ) {
                    ControlledOutcome::Returned(v) => v,
                    ControlledOutcome::Cancelled => {
                        for node in &mut proj_nodes {
                            if node.id == cur_proj_id {
                                node.violated = true;
                            }
                        }
                        let mut fail_step = step;
                        fail_step.handler_failed = true;
                        violation = Some(StatechartViolation {
                            kind: "work_limit".to_string(),
                            promise_name: None,
                            condition_line: 0,
                            condition_text: None,
                            detail: format!("timer `{timer_name}` exceeded work limit"),
                            violated_node: cur_proj_id.clone(),
                            trace: reconstruct_trace(&concrete_nodes, cur_idx, Some(fail_step)),
                        });
                        break 'bfs;
                    }
                    ControlledOutcome::Failed(d) | ControlledOutcome::Stopped(d) => {
                        for node in &mut proj_nodes {
                            if node.id == cur_proj_id {
                                node.violated = true;
                            }
                        }
                        let mut fail_step = step;
                        fail_step.handler_failed = true;
                        violation = Some(StatechartViolation {
                            kind: "handler_defect".to_string(),
                            promise_name: None,
                            condition_line: 0,
                            condition_text: None,
                            detail: format!("timer `{timer_name}` failed: {}", d.reason),
                            violated_node: cur_proj_id.clone(),
                            trace: reconstruct_trace(&concrete_nodes, cur_idx, Some(fail_step)),
                        });
                        break 'bfs;
                    }
                };
                let mut after_bytes = Vec::new();
                if encode_value(&file.types, svc.state_type, &after_state, &mut after_bytes)
                    .is_err()
                {
                    continue;
                }
                if let Some((pname, cline, ctext, detail)) = check_judges_for_step(
                    &mut step_proc,
                    &judges,
                    &StepJudgeInput {
                        tool_idx: None,
                        before_state: &before_val,
                        after_state: &after_state,
                        now_us: next_now,
                        tool_args: &[],
                        reply_cell: None,
                    },
                ) {
                    let target_label =
                        label_state(&image, opts.limits, svc.state_type, &after_bytes, view_fn)?;
                    let target_proj_id =
                        register_proj_label(&target_label, &mut label_to_id, &mut proj_nodes);
                    edge_set.insert((
                        cur_proj_id.clone(),
                        target_proj_id.clone(),
                        format!("every {timer_name} [VIOLATED]"),
                    ));
                    for node in &mut proj_nodes {
                        if node.id == target_proj_id {
                            node.violated = true;
                        }
                    }
                    violation = Some(StatechartViolation {
                        kind: "promise".to_string(),
                        promise_name: Some(pname),
                        condition_line: cline,
                        condition_text: ctext,
                        detail,
                        violated_node: target_proj_id,
                        trace: reconstruct_trace(&concrete_nodes, cur_idx, Some(step)),
                    });
                    break 'bfs;
                }

                let edge_label = format!("every {timer_name}");
                if let Some(&existing_idx) = seen_states.get(&after_bytes) {
                    let target_label = &concrete_nodes[existing_idx].label;
                    if let Some(target_proj_id) = label_to_id.get(target_label) {
                        edge_set.insert((cur_proj_id.clone(), target_proj_id.clone(), edge_label));
                    }
                } else if concrete_nodes.len() >= opts.max_states as usize {
                    truncated = true;
                } else {
                    let target_label =
                        label_state(&image, opts.limits, svc.state_type, &after_bytes, view_fn)?;
                    let target_proj_id =
                        register_proj_label(&target_label, &mut label_to_id, &mut proj_nodes);
                    edge_set.insert((cur_proj_id.clone(), target_proj_id, edge_label));
                    let new_idx = concrete_nodes.len();
                    seen_states.insert(after_bytes.clone(), new_idx);
                    concrete_nodes.push(ConcreteNode {
                        bytes: after_bytes,
                        now_us: next_now,
                        depth: cur_depth + 1,
                        label: target_label,
                        parent: Some((cur_idx, step)),
                    });
                    queue.push_back(new_idx);
                }
            }
        }
    }

    let deepest_idx = concrete_nodes
        .iter()
        .enumerate()
        .max_by_key(|(_, n)| n.depth)
        .map_or(0, |(i, _)| i);
    let representative_trace = reconstruct_trace(&concrete_nodes, deepest_idx, None);

    let edges: Vec<StatechartEdge> = edge_set
        .into_iter()
        .map(|(from, to, label)| StatechartEdge { from, to, label })
        .collect();
    let mermaid = render_mermaid(&proj_nodes, &edges, violation.is_some());

    Ok(StatechartReport {
        actor_name,
        module_name,
        is_durable,
        concrete_states: concrete_nodes.len(),
        projected_states: proj_nodes.len(),
        transitions,
        max_depth_reached,
        truncated,
        nodes: proj_nodes,
        edges,
        violation,
        representative_trace,
        mermaid,
    })
}

pub fn render_statechart_text(report: &StatechartReport) -> String {
    let mut out = String::new();
    let kind = if report.is_durable {
        "durable actor"
    } else {
        "actor"
    };
    let _ = writeln!(
        out,
        "{kind} {}.{} — {} concrete states, {} projected states, {} transitions, depth {}{}",
        report.module_name,
        report.actor_name,
        report.concrete_states,
        report.projected_states,
        report.transitions,
        report.max_depth_reached,
        if report.truncated { " (truncated)" } else { "" }
    );
    out.push('\n');
    out.push_str(&report.mermaid);
    if let Some(ref v) = report.violation {
        out.push('\n');
        let _ = writeln!(out, "VIOLATION ({}): {}", v.kind, v.detail);
        let _ = writeln!(out, "Shortest counterexample ({} steps):", v.trace.len());
        for (idx, step) in v.trace.iter().enumerate() {
            let mut ts = String::new();
            format_time(&mut ts, step.now_us);
            if step.is_timer {
                let _ = writeln!(
                    out,
                    "  {}. advance {} -> timer {} @ {ts}",
                    idx + 1,
                    format_mo_duration(step.duration_us),
                    step.name
                );
            } else {
                let reply = step.reply_display.as_deref().unwrap_or("<failed>");
                let _ = writeln!(
                    out,
                    "  {}. {}({}) -> {} @ {ts}",
                    idx + 1,
                    step.name,
                    step.args_display.join(", "),
                    reply
                );
            }
        }
    }
    out
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn render_statechart_json(report: &StatechartReport) -> String {
    let mut out = String::from("{\"record\":\"statechart\",\"actor\":");
    push_json_str(&mut out, &report.actor_name);
    out.push_str(",\"module\":");
    push_json_str(&mut out, &report.module_name);
    let _ = write!(
        out,
        ",\"durable\":{},\"concrete_states\":{},\"projected_states\":{},\"transitions\":{},\"max_depth_reached\":{},\"truncated\":{},\"nodes\":[",
        report.is_durable,
        report.concrete_states,
        report.projected_states,
        report.transitions,
        report.max_depth_reached,
        report.truncated
    );
    for (i, n) in report.nodes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"id\":");
        push_json_str(&mut out, &n.id);
        out.push_str(",\"label\":");
        push_json_str(&mut out, &n.label);
        let _ = write!(
            out,
            ",\"concrete_count\":{},\"violated\":{}}}",
            n.concrete_count, n.violated
        );
    }
    out.push_str("],\"edges\":[");
    for (i, e) in report.edges.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"from\":");
        push_json_str(&mut out, &e.from);
        out.push_str(",\"to\":");
        push_json_str(&mut out, &e.to);
        out.push_str(",\"label\":");
        push_json_str(&mut out, &e.label);
        out.push('}');
    }
    out.push_str("],\"mermaid\":");
    push_json_str(&mut out, &report.mermaid);
    out.push_str(",\"violation\":");
    match &report.violation {
        None => out.push_str("null"),
        Some(v) => {
            out.push_str("{\"kind\":");
            push_json_str(&mut out, &v.kind);
            out.push_str(",\"promise\":");
            match &v.promise_name {
                Some(p) => push_json_str(&mut out, p),
                None => out.push_str("null"),
            }
            let _ = write!(out, ",\"condition_line\":{}", v.condition_line);
            out.push_str(",\"condition\":");
            match &v.condition_text {
                Some(c) => push_json_str(&mut out, c),
                None => out.push_str("null"),
            }
            out.push_str(",\"detail\":");
            push_json_str(&mut out, &v.detail);
            out.push_str(",\"violated_node\":");
            push_json_str(&mut out, &v.violated_node);
            out.push_str(",\"trace\":[");
            for (i, s) in v.trace.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str("{\"timer\":");
                out.push_str(if s.is_timer { "true" } else { "false" });
                out.push_str(",\"name\":");
                push_json_str(&mut out, &s.name);
                out.push_str(",\"args\":[");
                for (j, a) in s.args_display.iter().enumerate() {
                    if j > 0 {
                        out.push(',');
                    }
                    push_json_str(&mut out, a);
                }
                let _ = write!(
                    out,
                    "],\"duration_us\":{},\"now_us\":{}",
                    s.duration_us, s.now_us
                );
                out.push_str(",\"reply\":");
                match &s.reply_display {
                    Some(r) => push_json_str(&mut out, r),
                    None => out.push_str("null"),
                }
                out.push('}');
            }
            out.push_str("]}");
        }
    }
    out.push_str("}\n");
    out
}

fn module_name_for_path(path: &std::path::Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let mut name = String::new();
    for part in stem.split(['-', '_']) {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            name.push(first.to_ascii_uppercase());
            for ch in chars {
                name.push(ch.to_ascii_lowercase());
            }
        }
    }
    if name.is_empty() { None } else { Some(name) }
}

fn rewrite_module_header(source: &str, dest_path: Option<&std::path::Path>) -> String {
    let Some(target_mod) = dest_path.and_then(module_name_for_path) else {
        return source.to_string();
    };
    let mut out = String::with_capacity(source.len() + 16);
    let mut replaced = false;
    for line in source.split_inclusive('\n') {
        if !replaced && line.starts_with("module ") {
            let nl = if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            let _ = write!(out, "module {target_mod}{nl}");
            replaced = true;
        } else {
            out.push_str(line);
        }
    }
    out
}

pub fn render_statechart_test(
    entry_source: &str,
    report: &StatechartReport,
    dest_path: Option<&std::path::Path>,
) -> String {
    let mut out = rewrite_module_header(entry_source, dest_path);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push('\n');
    let mut epoch_ts = String::new();
    format_time(&mut epoch_ts, RECOVERY_EPOCH);

    if let Some(ref v) = report.violation {
        let _ = writeln!(
            out,
            "test \"statechart counterexample for {}\"",
            report.actor_name
        );
        let _ = writeln!(
            out,
            "  actor_ref = Actor.start_at({}, Time.parse(\"{epoch_ts}\") or stop \"time\")",
            report.actor_name
        );
        let len = v.trace.len();
        for (idx, step) in v.trace.iter().enumerate() {
            let is_last = idx + 1 == len;
            if !is_last {
                if step.is_timer {
                    let _ = writeln!(
                        out,
                        "  Actor.advance(actor_ref, {})",
                        format_mo_duration(step.duration_us)
                    );
                } else {
                    let mut call =
                        format!("Actor.send(actor_ref, {}.{}", report.actor_name, step.name);
                    for a in &step.args_mo {
                        let _ = write!(call, ", {a}");
                    }
                    call.push(')');
                    let _ = writeln!(out, "  _step_{idx} = {call}");
                }
                continue;
            }
            let mut ts = String::new();
            format_time(&mut ts, step.now_us);
            if step.is_timer {
                out.push_str("  before = Actor.state(actor_ref)\n");
                let _ = writeln!(out, "  now = Time.parse(\"{ts}\") or stop \"time\"");
                let _ = writeln!(
                    out,
                    "  Actor.advance(actor_ref, {})",
                    format_mo_duration(step.duration_us)
                );
                out.push_str("  after = Actor.state(actor_ref)\n");
                if let Some(ref cond) = v.condition_text {
                    let _ = writeln!(out, "  assert ({cond})");
                } else {
                    out.push_str("  assert false\n");
                }
            } else if step.handler_failed {
                let mut call = format!("Actor.send(actor_ref, {}.{}", report.actor_name, step.name);
                for a in &step.args_mo {
                    let _ = write!(call, ", {a}");
                }
                call.push(')');
                let _ = writeln!(out, "  assert {call} is Ok(_)");
            } else {
                for (pname, arg_lit) in step.param_names.iter().zip(step.args_mo.iter()) {
                    if !pname.is_empty() && !pname.starts_with('_') {
                        let _ = writeln!(out, "  {pname} = {arg_lit}");
                    }
                }
                out.push_str("  before = Actor.state(actor_ref)\n");
                let _ = writeln!(out, "  now = Time.parse(\"{ts}\") or stop \"time\"");
                let mut call = format!("Actor.send(actor_ref, {}.{}", report.actor_name, step.name);
                for (pname, arg_lit) in step.param_names.iter().zip(step.args_mo.iter()) {
                    if !pname.is_empty() && !pname.starts_with('_') {
                        let _ = write!(call, ", {pname}");
                    } else {
                        let _ = write!(call, ", {arg_lit}");
                    }
                }
                call.push(')');
                let _ = writeln!(out, "  step_last = {call}");
                out.push_str("  after = Actor.state(actor_ref)\n");
                if let Some(ref cond) = v.condition_text {
                    out.push_str("  case step_last\n");
                    let _ = writeln!(out, "    Ok(reply): assert ({cond})");
                    out.push_str("    Error(_): assert false\n");
                    out.push_str("  end\n");
                } else {
                    out.push_str("  assert step_last is Ok(_)\n");
                }
            }
        }
        out.push_str("end\n");
    } else {
        let _ = writeln!(out, "test \"statechart path for {}\"", report.actor_name);
        let _ = writeln!(
            out,
            "  actor_ref = Actor.start_at({}, Time.parse(\"{epoch_ts}\") or stop \"time\")",
            report.actor_name
        );
        for step in &report.representative_trace {
            if step.is_timer {
                let _ = writeln!(
                    out,
                    "  Actor.advance(actor_ref, {})",
                    format_mo_duration(step.duration_us)
                );
            } else {
                let mut call = format!("Actor.send(actor_ref, {}.{}", report.actor_name, step.name);
                for a in &step.args_mo {
                    let _ = write!(call, ", {a}");
                }
                call.push(')');
                let _ = writeln!(out, "  assert {call} is Ok(_)");
            }
        }
        out.push_str("  _final_state = Actor.state(actor_ref)\n");
        out.push_str("end\n");
    }
    out
}
