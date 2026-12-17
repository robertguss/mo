use std::collections::{HashSet, VecDeque};
use std::rc::Rc;

use mo_bytecode::types::TypeTable;
use mo_bytecode::{BigIntSign, Capability, CaseShape, TypeKind};
use mo_def::limits::{
    MO_LIMIT_COLLECTION_SIZE, MO_LIMIT_SAVED_BYTES, MO_LIMIT_SAVED_DEPTH, MO_LIMIT_SAVED_NODES,
    MO_LIMIT_VALUE_BYTES, MO_TIME_MAX_US, MO_TIME_MIN_US,
};

use crate::table::{MoMap, MoSet};
use crate::{ChargedBytes, Heap, HeapBudget, HeapObj, ProcessPid, Value};

const SAVED_MAGIC: &[u8; 5] = b"MOSV\x01";
const MESSAGE_MAGIC: &[u8; 4] = b"MOMS";
const PROCESS_MESSAGE_MAGIC: &[u8; 5] = b"MOPM\x01";
const TAG_CAP_PID: u8 = 200;
const TAG_CAP_MONITOR_REF: u8 = 201;
const TAG_CAP_PROCESS_ID: u8 = 202;
const SAVED_NO_TAG: u8 = 255;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SchemaMode {
    Saved,
    ProcessHandles,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedError {
    TooLarge,
    Depth,
    Nodes,
    Memory,
    Invalid,
}

impl SavedError {
    pub const fn refusal_message(self) -> &'static str {
        match self {
            Self::TooLarge => "MO_LIMIT_SAVED_BYTES (16777216)",
            Self::Depth => "MO_LIMIT_SAVED_DEPTH (128)",
            Self::Nodes => "MO_LIMIT_SAVED_NODES (1048576)",
            Self::Memory => "allocation (--max-heap or native memory)",
            Self::Invalid => "invalid saved value",
        }
    }
}

fn saved_tag(kind: TypeKind) -> u8 {
    match kind {
        TypeKind::Unit => 0,
        TypeKind::Bool => 1,
        TypeKind::Byte => 2,
        TypeKind::Int => 3,
        TypeKind::Float => 4,
        TypeKind::Char => 5,
        TypeKind::Time => 6,
        TypeKind::Duration => 7,
        TypeKind::Decimal => 8,
        TypeKind::Range => 9,
        TypeKind::Text => 10,
        TypeKind::Bytes => 11,
        TypeKind::BigInt => 12,
        TypeKind::Tuple => 13,
        TypeKind::List => 14,
        TypeKind::Set => 15,
        TypeKind::Map => 16,
        TypeKind::Record => 17,
        TypeKind::Choice => 18,
        TypeKind::Function | TypeKind::Env | TypeKind::Capability => SAVED_NO_TAG,
    }
}

enum Output<'a> {
    Plain(&'a mut Vec<u8>),
    Charged(&'a mut crate::ChargedBytes),
}

impl Output<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Plain(bytes) => bytes.len(),
            Self::Charged(bytes) => bytes.as_slice().len(),
        }
    }

    fn append(&mut self, data: &[u8]) -> Result<(), SavedError> {
        match self {
            Self::Plain(bytes) => {
                bytes.extend_from_slice(data);
                Ok(())
            }
            Self::Charged(bytes) => bytes.extend(data).map_err(|_| SavedError::Memory),
        }
    }
}

struct Writer<'a> {
    out: Output<'a>,
    limit: usize,
    track_sharing: bool,
    shared: bool,
    visited: HashSet<usize>,
    allow_process_handles: bool,
    canonical: bool,
    has_nan: bool,
}

impl<'a> Writer<'a> {
    fn new(out: &'a mut Vec<u8>, limit: usize, track_sharing: bool) -> Self {
        Self {
            out: Output::Plain(out),
            limit,
            track_sharing,
            shared: false,
            visited: HashSet::new(),
            allow_process_handles: false,
            canonical: false,
            has_nan: false,
        }
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), SavedError> {
        if bytes.len() > self.limit.saturating_sub(self.out.len()) {
            return Err(SavedError::TooLarge);
        }
        self.out.append(bytes)
    }

    fn write_u8(&mut self, v: u8) -> Result<(), SavedError> {
        self.append(&[v])
    }

    fn write_u32(&mut self, v: u32) -> Result<(), SavedError> {
        self.append(&v.to_le_bytes())
    }

    fn write_u64(&mut self, v: u64) -> Result<(), SavedError> {
        self.append(&v.to_le_bytes())
    }

    fn write_name(&mut self, text: Option<&str>) -> Result<(), SavedError> {
        let s = text.unwrap_or("");
        let len = u32::try_from(s.len()).map_err(|_| SavedError::TooLarge)?;
        self.write_u32(len)?;
        self.append(s.as_bytes())
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "recursive schema serializer threads cycle table, name overrides, schema mode, and writer"
)]
fn write_schema_inner(
    types: &TypeTable,
    index: u32,
    depth: u32,
    seen: &mut [Option<u32>],
    next: &mut u32,
    name_overrides: Option<&[Option<&str>]>,
    mode: SchemaMode,
    w: &mut Writer<'_>,
) -> Result<(), SavedError> {
    if depth as u64 == MO_LIMIT_SAVED_DEPTH {
        return Err(SavedError::Depth);
    }
    if let Some(prev) = seen[index as usize] {
        w.write_u8(255)?;
        return w.write_u32(prev);
    }
    seen[index as usize] = Some(*next);
    *next += 1;

    let t = types.get(index);
    let tag = if t.kind == TypeKind::Capability && mode == SchemaMode::ProcessHandles {
        match t.capability {
            Some(Capability::Pid) => TAG_CAP_PID,
            Some(Capability::MonitorRef) => TAG_CAP_MONITOR_REF,
            Some(Capability::ProcessId) => TAG_CAP_PROCESS_ID,
            _ => return Err(SavedError::Invalid),
        }
    } else {
        let raw = saved_tag(t.kind);
        if raw == SAVED_NO_TAG {
            return Err(SavedError::Invalid);
        }
        raw
    };
    w.write_u8(tag)?;
    if matches!(t.kind, TypeKind::Record | TypeKind::Choice) {
        let override_name = name_overrides
            .and_then(|ov| ov.get(index as usize))
            .and_then(|v| *v);
        w.write_name(override_name.or(t.name.as_deref()))?;
    }
    w.write_u32(t.parameters.len() as u32)?;
    for &p in &t.parameters {
        write_schema_inner(types, p, depth + 1, seen, next, name_overrides, mode, w)?;
    }

    let groups = if t.kind == TypeKind::Choice {
        t.cases.len()
    } else {
        1
    };
    w.write_u32(groups as u32)?;
    for c in 0..groups {
        let fields = if t.kind == TypeKind::Choice {
            let case = &t.cases[c];
            w.write_name(Some(case.name.as_str()))?;
            w.write_u8(u8::from(case.unnamed))?;
            &case.fields
        } else {
            &t.fields
        };
        w.write_u32(fields.len() as u32)?;
        for f in fields {
            w.write_name(f.name.as_deref())?;
            write_schema_inner(types, f.ty, depth + 1, seen, next, name_overrides, mode, w)?;
        }
    }
    Ok(())
}

fn write_schema_mode(
    types: &TypeTable,
    ty: u32,
    name_overrides: Option<&[Option<&str>]>,
    mode: SchemaMode,
    out: &mut Vec<u8>,
) -> Result<(), SavedError> {
    let start = out.len();
    let mut seen = vec![None; types.items.len()];
    let mut next = 0u32;
    let mut w = Writer::new(out, start + MO_LIMIT_SAVED_BYTES as usize, false);
    if let Err(e) = write_schema_inner(
        types,
        ty,
        0,
        &mut seen,
        &mut next,
        name_overrides,
        mode,
        &mut w,
    ) {
        out.truncate(start);
        return Err(e);
    }
    Ok(())
}

pub fn write_schema_with_overrides(
    types: &TypeTable,
    ty: u32,
    name_overrides: Option<&[Option<&str>]>,
    out: &mut Vec<u8>,
) -> Result<(), SavedError> {
    write_schema_mode(types, ty, name_overrides, SchemaMode::Saved, out)
}

pub fn write_schema(types: &TypeTable, ty: u32, out: &mut Vec<u8>) -> Result<(), SavedError> {
    write_schema_with_overrides(types, ty, None, out)
}

pub fn write_process_schema(
    types: &TypeTable,
    ty: u32,
    out: &mut Vec<u8>,
) -> Result<(), SavedError> {
    write_schema_mode(types, ty, None, SchemaMode::ProcessHandles, out)
}

fn encode_inner(
    types: &TypeTable,
    ty: u32,
    val: &Value,
    w: &mut Writer<'_>,
    depth: u32,
    nodes: &mut u32,
    node_limit: u32,
) -> Result<(), SavedError> {
    if depth as u64 == MO_LIMIT_SAVED_DEPTH {
        return Err(SavedError::Depth);
    }
    if *nodes == node_limit {
        return Err(SavedError::Nodes);
    }
    *nodes += 1;

    if w.track_sharing && !w.shared {
        let heap_ref = match val {
            Value::Ref(r) => Some(r),
            Value::ChoiceRef { tag, payload } if types.case_shape(ty, *tag) == CaseShape::Boxed => {
                Some(payload)
            }
            _ => None,
        };
        if let Some(r) = heap_ref
            && (r.is_immortal() || !w.visited.insert(r.node_id()))
        {
            w.shared = true;
        }
    }

    let t = types.get(ty);
    match t.kind {
        TypeKind::Unit => Ok(()),
        TypeKind::Bool => w.write_u8(u8::from(val.as_bool())),
        TypeKind::Byte => w.write_u8(val.as_byte()),
        TypeKind::Char => w.write_u32(val.as_char() as u32),
        TypeKind::Int => w.write_u64(val.as_int() as u64),
        TypeKind::Time => w.write_u64(val.as_time() as u64),
        TypeKind::Duration => w.write_u64(val.as_duration() as u64),
        TypeKind::Float => {
            let f = val.as_float();
            if w.canonical {
                if f.is_nan() {
                    w.has_nan = true;
                    w.write_u64(0x7ff8_0000_0000_0000)
                } else if f == 0.0 {
                    w.write_u64(0.0f64.to_bits())
                } else {
                    w.write_u64(f.to_bits())
                }
            } else {
                w.write_u64(f.to_bits())
            }
        }
        TypeKind::Decimal => {
            let bits = val.as_decimal() as u128;
            w.write_u64(bits as u64)?;
            w.write_u64((bits >> 64) as u64)
        }
        TypeKind::Range => {
            let (start, end) = val.as_range();
            w.write_u64(start as u64)?;
            w.write_u64(end as u64)
        }
        TypeKind::Text => {
            let b = val.as_text().as_bytes();
            let len = u32::try_from(b.len()).map_err(|_| SavedError::TooLarge)?;
            w.write_u32(len)?;
            w.append(b)
        }
        TypeKind::Bytes => {
            let b = val.as_bytes();
            let len = u32::try_from(b.len()).map_err(|_| SavedError::TooLarge)?;
            w.write_u32(len)?;
            w.append(b)
        }
        TypeKind::BigInt => {
            let (sign, mag) = val.as_bigint();
            w.write_u8(sign as u8)?;
            let len = u32::try_from(mag.len()).map_err(|_| SavedError::TooLarge)?;
            w.write_u32(len)?;
            w.append(mag)
        }
        TypeKind::Map => {
            let map = val.as_map();
            w.write_u32(map.len() as u32)?;
            if w.canonical {
                let mut entries = Vec::with_capacity(map.len());
                let remaining = w.limit.saturating_sub(w.out.len());
                for (k, v) in map.iter() {
                    let mut buf = Vec::new();
                    let mut sub = Writer::new(&mut buf, remaining, false);
                    sub.canonical = true;
                    sub.allow_process_handles = w.allow_process_handles;
                    encode_inner(
                        types,
                        t.parameters[0],
                        k,
                        &mut sub,
                        depth + 1,
                        nodes,
                        node_limit,
                    )?;
                    encode_inner(
                        types,
                        t.parameters[1],
                        v,
                        &mut sub,
                        depth + 1,
                        nodes,
                        node_limit,
                    )?;
                    w.has_nan |= sub.has_nan;
                    entries.push(buf);
                }
                entries.sort();
                for entry in entries {
                    w.append(&entry)?;
                }
                return Ok(());
            }
            for (k, v) in map.iter() {
                encode_inner(types, t.parameters[0], k, w, depth + 1, nodes, node_limit)?;
                encode_inner(types, t.parameters[1], v, w, depth + 1, nodes, node_limit)?;
            }
            Ok(())
        }
        TypeKind::Set => {
            let set = val.as_set();
            w.write_u32(set.len() as u32)?;
            if w.canonical {
                let mut entries = Vec::with_capacity(set.len());
                let remaining = w.limit.saturating_sub(w.out.len());
                for item in set.iter() {
                    let mut buf = Vec::new();
                    let mut sub = Writer::new(&mut buf, remaining, false);
                    sub.canonical = true;
                    sub.allow_process_handles = w.allow_process_handles;
                    encode_inner(
                        types,
                        t.parameters[0],
                        item,
                        &mut sub,
                        depth + 1,
                        nodes,
                        node_limit,
                    )?;
                    w.has_nan |= sub.has_nan;
                    entries.push(buf);
                }
                entries.sort();
                for entry in entries {
                    w.append(&entry)?;
                }
                return Ok(());
            }
            for item in set.iter() {
                encode_inner(
                    types,
                    t.parameters[0],
                    item,
                    w,
                    depth + 1,
                    nodes,
                    node_limit,
                )?;
            }
            Ok(())
        }
        TypeKind::List => {
            let list = val.as_list();
            w.write_u32(list.len() as u32)?;
            for item in list.iter() {
                encode_inner(
                    types,
                    t.parameters[0],
                    item,
                    w,
                    depth + 1,
                    nodes,
                    node_limit,
                )?;
            }
            Ok(())
        }
        TypeKind::Record => {
            let HeapObj::Record { fields, .. } = val.as_heap_ref().obj() else {
                return Err(SavedError::Invalid);
            };
            w.write_u32(fields.len() as u32)?;
            for (f, field_def) in fields.iter().zip(&t.fields) {
                encode_inner(types, field_def.ty, f, w, depth + 1, nodes, node_limit)?;
            }
            Ok(())
        }
        TypeKind::Tuple => {
            let HeapObj::Tuple { fields, .. } = val.as_heap_ref().obj() else {
                return Err(SavedError::Invalid);
            };
            w.write_u32(fields.len() as u32)?;
            for (f, &param_ty) in fields.iter().zip(&t.parameters) {
                encode_inner(types, param_ty, f, w, depth + 1, nodes, node_limit)?;
            }
            Ok(())
        }
        TypeKind::Choice => {
            let tag = val.as_tag();
            w.write_u32(tag)?;
            let case = &t.cases[tag as usize];
            w.write_u32(case.fields.len() as u32)?;
            match types.case_shape(ty, tag) {
                CaseShape::Empty => Ok(()),
                CaseShape::Inline => match val {
                    Value::ChoiceInline { tag: choice, bits } => {
                        let fty = case.fields[0].ty;
                        let child = crate::hash::inline_payload_to_value(
                            choice.payload(*bits),
                            types.get(fty).kind,
                        );
                        encode_inner(types, fty, &child, w, depth + 1, nodes, node_limit)
                    }
                    _ => Err(SavedError::Invalid),
                },
                CaseShape::Ref => match val {
                    Value::ChoiceRef { payload, .. } => {
                        let fty = case.fields[0].ty;
                        let child = Value::Ref(payload.clone());
                        encode_inner(types, fty, &child, w, depth + 1, nodes, node_limit)
                    }
                    _ => Err(SavedError::Invalid),
                },
                CaseShape::Boxed => match val {
                    Value::ChoiceRef { payload, .. } => {
                        let HeapObj::CaseBlock { fields, .. } = payload.obj() else {
                            return Err(SavedError::Invalid);
                        };
                        for (f, field_def) in fields.iter().zip(&case.fields) {
                            encode_inner(types, field_def.ty, f, w, depth + 1, nodes, node_limit)?;
                        }
                        Ok(())
                    }
                    _ => Err(SavedError::Invalid),
                },
            }
        }
        TypeKind::Capability if w.allow_process_handles => {
            let cap = val.as_capability();
            match t.capability {
                Some(Capability::Pid) => {
                    let pid = cap
                        .inner
                        .downcast_ref::<ProcessPid>()
                        .ok_or(SavedError::Invalid)?;
                    w.write_u64(pid.mailbox_id)?;
                    w.write_u64(pid.owner_pid)?;
                    w.write_u64(pid.scheduler_id)
                }
                Some(Capability::MonitorRef | Capability::ProcessId) => {
                    let id = cap.inner.downcast_ref::<u64>().ok_or(SavedError::Invalid)?;
                    w.write_u64(*id)
                }
                _ => Err(SavedError::Invalid),
            }
        }
        TypeKind::Function | TypeKind::Env | TypeKind::Capability => Err(SavedError::Invalid),
    }
}

pub fn encode_value_budget(
    types: &TypeTable,
    ty: u32,
    val: &Value,
    byte_limit: usize,
    node_limit: u32,
    out: &mut Vec<u8>,
) -> Result<u32, SavedError> {
    let mut shape = Vec::new();
    write_schema(types, ty, &mut shape)?;

    let mut bytes = Vec::new();
    let mut w = Writer::new(&mut bytes, byte_limit, false);
    w.append(SAVED_MAGIC)?;
    let shape_len = u32::try_from(shape.len()).map_err(|_| SavedError::TooLarge)?;
    w.write_u32(shape_len)?;
    w.append(&shape)?;
    let mut nodes = 0u32;
    encode_inner(types, ty, val, &mut w, 0, &mut nodes, node_limit)?;
    out.extend_from_slice(&bytes);
    Ok(nodes)
}

pub fn encode_value_charged(
    heap: &Heap,
    types: &TypeTable,
    ty: u32,
    value: &Value,
) -> Result<crate::ChargedBytes, SavedError> {
    let mut shape = Vec::new();
    write_schema(types, ty, &mut shape)?;
    let mut bytes = crate::ChargedBytes::new(heap.budget().clone());
    let mut writer = Writer {
        out: Output::Charged(&mut bytes),
        limit: MO_LIMIT_SAVED_BYTES as usize,
        track_sharing: false,
        shared: false,
        visited: HashSet::new(),
        allow_process_handles: false,
        canonical: false,
        has_nan: false,
    };
    writer.append(SAVED_MAGIC)?;
    writer.write_u32(u32::try_from(shape.len()).map_err(|_| SavedError::TooLarge)?)?;
    writer.append(&shape)?;
    encode_inner(
        types,
        ty,
        value,
        &mut writer,
        0,
        &mut 0,
        MO_LIMIT_SAVED_NODES as u32,
    )?;
    Ok(bytes)
}

pub fn encode_value_unshared(
    types: &TypeTable,
    ty: u32,
    val: &Value,
    out: &mut Vec<u8>,
) -> Result<bool, SavedError> {
    let mut shape = Vec::new();
    write_schema(types, ty, &mut shape)?;

    let mut bytes = Vec::new();
    let mut w = Writer::new(&mut bytes, MO_LIMIT_SAVED_BYTES as usize, true);
    w.append(SAVED_MAGIC)?;
    let shape_len = u32::try_from(shape.len()).map_err(|_| SavedError::TooLarge)?;
    w.write_u32(shape_len)?;
    w.append(&shape)?;
    let mut nodes = 0u32;
    encode_inner(
        types,
        ty,
        val,
        &mut w,
        0,
        &mut nodes,
        MO_LIMIT_SAVED_NODES as u32,
    )?;
    let unshared = !w.shared;
    out.extend_from_slice(&bytes);
    Ok(unshared)
}

pub struct CanonicalEncoding {
    pub bytes: Vec<u8>,
    pub has_nan: bool,
}

fn strip_module_qualifiers_from_type_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut token = String::new();
    let flush = |tok: &mut String, dst: &mut String| {
        if tok.is_empty() {
            return;
        }
        if let Some((_, short)) = tok.rsplit_once('.') {
            dst.push_str(short);
        } else {
            dst.push_str(tok);
        }
        tok.clear();
    };
    for ch in name.chars() {
        if matches!(ch, '(' | ')' | ',' | ' ') {
            flush(&mut token, &mut out);
            out.push(ch);
        } else {
            token.push(ch);
        }
    }
    flush(&mut token, &mut out);
    out
}

pub fn encode_canonical_value(
    types: &TypeTable,
    ty: u32,
    val: &Value,
    strip_module_qualifiers: bool,
) -> Result<CanonicalEncoding, SavedError> {
    let owned_overrides: Vec<Option<String>> = if strip_module_qualifiers {
        types
            .items
            .iter()
            .map(|td| {
                td.name
                    .as_deref()
                    .map(strip_module_qualifiers_from_type_name)
            })
            .collect()
    } else {
        Vec::new()
    };
    let override_refs: Vec<Option<&str>> = owned_overrides.iter().map(|s| s.as_deref()).collect();
    let mut shape = Vec::new();
    write_schema_with_overrides(
        types,
        ty,
        if strip_module_qualifiers {
            Some(&override_refs)
        } else {
            None
        },
        &mut shape,
    )?;

    let mut bytes = Vec::new();
    let mut w = Writer::new(&mut bytes, MO_LIMIT_SAVED_BYTES as usize, false);
    w.canonical = true;
    w.append(SAVED_MAGIC)?;
    let shape_len = u32::try_from(shape.len()).map_err(|_| SavedError::TooLarge)?;
    w.write_u32(shape_len)?;
    w.append(&shape)?;
    let mut nodes = 0u32;
    encode_inner(
        types,
        ty,
        val,
        &mut w,
        0,
        &mut nodes,
        MO_LIMIT_SAVED_NODES as u32,
    )?;
    let has_nan = w.has_nan;
    Ok(CanonicalEncoding { bytes, has_nan })
}

pub fn encode_value(
    types: &TypeTable,
    ty: u32,
    val: &Value,
    out: &mut Vec<u8>,
) -> Result<(), SavedError> {
    encode_value_budget(
        types,
        ty,
        val,
        MO_LIMIT_SAVED_BYTES as usize,
        MO_LIMIT_SAVED_NODES as u32,
        out,
    )?;
    Ok(())
}

pub fn encode_message(
    types: &TypeTable,
    ty: u32,
    val: &Value,
    byte_limit: usize,
) -> Result<Vec<u8>, SavedError> {
    let mut bytes = Vec::new();
    let mut w = Writer {
        out: Output::Plain(&mut bytes),
        limit: byte_limit,
        track_sharing: false,
        shared: false,
        visited: HashSet::new(),
        allow_process_handles: true,
        canonical: false,
        has_nan: false,
    };
    w.append(MESSAGE_MAGIC)?;
    w.write_u32(ty)?;
    let mut nodes = 0u32;
    encode_inner(
        types,
        ty,
        val,
        &mut w,
        0,
        &mut nodes,
        MO_LIMIT_SAVED_NODES as u32,
    )?;
    Ok(bytes)
}

pub fn encode_message_charged(
    budget: &HeapBudget,
    types: &TypeTable,
    ty: u32,
    val: &Value,
    byte_limit: usize,
) -> Result<ChargedBytes, SavedError> {
    let mut bytes = ChargedBytes::new(budget.clone());
    let mut w = Writer {
        out: Output::Charged(&mut bytes),
        limit: byte_limit,
        track_sharing: false,
        shared: false,
        visited: HashSet::new(),
        allow_process_handles: true,
        canonical: false,
        has_nan: false,
    };
    w.append(MESSAGE_MAGIC)?;
    w.write_u32(ty)?;
    let mut nodes = 0u32;
    encode_inner(
        types,
        ty,
        val,
        &mut w,
        0,
        &mut nodes,
        MO_LIMIT_SAVED_NODES as u32,
    )?;
    Ok(bytes)
}

pub fn encode_process_message(
    types: &TypeTable,
    ty: u32,
    val: &Value,
    byte_limit: usize,
) -> Result<Vec<u8>, SavedError> {
    let mut shape = Vec::new();
    write_process_schema(types, ty, &mut shape)?;

    let mut bytes = Vec::new();
    let mut w = Writer {
        out: Output::Plain(&mut bytes),
        limit: byte_limit,
        track_sharing: false,
        shared: false,
        visited: HashSet::new(),
        allow_process_handles: true,
        canonical: false,
        has_nan: false,
    };
    w.append(PROCESS_MESSAGE_MAGIC)?;
    let shape_len = u32::try_from(shape.len()).map_err(|_| SavedError::TooLarge)?;
    w.write_u32(shape_len)?;
    w.append(&shape)?;
    let mut nodes = 0u32;
    encode_inner(
        types,
        ty,
        val,
        &mut w,
        0,
        &mut nodes,
        MO_LIMIT_SAVED_NODES as u32,
    )?;
    Ok(bytes)
}

pub fn encode_process_message_charged(
    budget: &HeapBudget,
    types: &TypeTable,
    ty: u32,
    val: &Value,
    byte_limit: usize,
) -> Result<ChargedBytes, SavedError> {
    let mut shape = Vec::new();
    write_process_schema(types, ty, &mut shape)?;

    let mut bytes = ChargedBytes::new(budget.clone());
    let mut w = Writer {
        out: Output::Charged(&mut bytes),
        limit: byte_limit,
        track_sharing: false,
        shared: false,
        visited: HashSet::new(),
        allow_process_handles: true,
        canonical: false,
        has_nan: false,
    };
    w.append(PROCESS_MESSAGE_MAGIC)?;
    let shape_len = u32::try_from(shape.len()).map_err(|_| SavedError::TooLarge)?;
    w.write_u32(shape_len)?;
    w.append(&shape)?;
    let mut nodes = 0u32;
    encode_inner(
        types,
        ty,
        val,
        &mut w,
        0,
        &mut nodes,
        MO_LIMIT_SAVED_NODES as u32,
    )?;
    Ok(bytes)
}

pub fn retag_message_type(
    bytes: &[u8],
    expected_old_ty: u32,
    new_ty: u32,
) -> Result<Vec<u8>, SavedError> {
    if bytes.len() < 8 || &bytes[..4] != MESSAGE_MAGIC {
        return Err(SavedError::Invalid);
    }
    let old_ty = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if old_ty != expected_old_ty {
        return Err(SavedError::Invalid);
    }
    let mut out = bytes.to_vec();
    out[4..8].copy_from_slice(&new_ty.to_le_bytes());
    Ok(out)
}

pub fn check_process_message_schema(
    bytes: &[u8],
    expected_schema: &[u8],
) -> Result<(), SavedError> {
    if bytes.len() < 9 || &bytes[..5] != PROCESS_MESSAGE_MAGIC {
        return Err(SavedError::Invalid);
    }
    let shape_len = u32::from_le_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]) as usize;
    if shape_len > bytes.len().saturating_sub(9) {
        return Err(SavedError::Invalid);
    }
    if &bytes[9..9 + shape_len] != expected_schema {
        return Err(SavedError::Invalid);
    }
    Ok(())
}

struct Decoder<'a> {
    heap: &'a Heap,
    types: &'a TypeTable,
    bytes: &'a [u8],
    pos: usize,
    nodes: u32,
    node_limit: u32,
    allow_process_handles: bool,
}

impl<'a> Decoder<'a> {
    fn read_slice(&mut self, n: usize) -> Result<&'a [u8], SavedError> {
        if n > self.bytes.len().saturating_sub(self.pos) {
            return Err(SavedError::Invalid);
        }
        let s = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn read_u8(&mut self) -> Result<u8, SavedError> {
        Ok(self.read_slice(1)?[0])
    }

    fn read_u32(&mut self) -> Result<u32, SavedError> {
        let s = self.read_slice(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, SavedError> {
        let s = self.read_slice(8)?;
        Ok(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }
}

fn decode_inner(d: &mut Decoder<'_>, ty: u32, depth: u32) -> Result<Value, SavedError> {
    if depth as u64 == MO_LIMIT_SAVED_DEPTH {
        return Err(SavedError::Depth);
    }
    if d.nodes == d.node_limit {
        return Err(SavedError::Nodes);
    }
    d.nodes += 1;

    let t = d.types.get(ty);
    match t.kind {
        TypeKind::Unit => Ok(Value::Unit),
        TypeKind::Bool => match d.read_u8()? {
            0 => Ok(Value::Bool(false)),
            1 => Ok(Value::Bool(true)),
            _ => Err(SavedError::Invalid),
        },
        TypeKind::Byte => Ok(Value::Byte(d.read_u8()?)),
        TypeKind::Char => {
            let code = d.read_u32()?;
            let ch = char::from_u32(code).ok_or(SavedError::Invalid)?;
            Ok(Value::Char(ch))
        }
        TypeKind::Int => Ok(Value::Int(d.read_u64()? as i64)),
        TypeKind::Float => Ok(Value::Float(f64::from_bits(d.read_u64()?))),
        TypeKind::Time => {
            let v = d.read_u64()? as i64;
            if !(MO_TIME_MIN_US..=MO_TIME_MAX_US).contains(&v) {
                return Err(SavedError::Invalid);
            }
            Ok(Value::Time(v))
        }
        TypeKind::Duration => Ok(Value::Duration(d.read_u64()? as i64)),
        TypeKind::Decimal => {
            let lo = d.read_u64()?;
            let hi = d.read_u64()?;
            let bits = (u128::from(hi) << 64) | u128::from(lo);
            if bits == (1u128 << 127) {
                return Err(SavedError::Invalid);
            }
            d.heap.decimal(bits as i128).map_err(|_| SavedError::Memory)
        }
        TypeKind::Range => {
            let start = d.read_u64()? as i64;
            let end = d.read_u64()? as i64;
            d.heap.range(start, end).map_err(|_| SavedError::Memory)
        }
        TypeKind::Text => {
            let len = d.read_u32()? as usize;
            if len as u64 > MO_LIMIT_VALUE_BYTES {
                return Err(SavedError::Invalid);
            }
            let raw = d.read_slice(len)?;
            let s = std::str::from_utf8(raw).map_err(|_| SavedError::Invalid)?;
            d.heap
                .alloc_text(s.to_string())
                .map_err(|_| SavedError::Memory)
        }
        TypeKind::Bytes => {
            let len = d.read_u32()? as usize;
            if len as u64 > MO_LIMIT_VALUE_BYTES {
                return Err(SavedError::Invalid);
            }
            let raw = d.read_slice(len)?;
            d.heap
                .alloc_bytes(raw.to_vec())
                .map_err(|_| SavedError::Memory)
        }
        TypeKind::BigInt => {
            let sign_byte = d.read_u8()?;
            let sign = BigIntSign::from_u32(u32::from(sign_byte)).ok_or(SavedError::Invalid)?;
            let len = d.read_u32()? as usize;
            if len as u64 > MO_LIMIT_VALUE_BYTES {
                return Err(SavedError::Invalid);
            }
            let mag = d.read_slice(len)?;
            if !crate::bigint::is_canonical(sign, mag) {
                return Err(SavedError::Invalid);
            }
            d.heap
                .alloc_bigint(sign, mag.to_vec())
                .map_err(|_| SavedError::Memory)
        }
        TypeKind::List => {
            let count = d.read_u32()? as u64;
            if count > MO_LIMIT_COLLECTION_SIZE
                || count > u64::from(d.node_limit) - u64::from(d.nodes)
            {
                return Err(SavedError::Invalid);
            }
            let elem_ty = t.parameters[0];
            let mut items = VecDeque::with_capacity(count as usize);
            for _ in 0..count {
                items.push_back(decode_inner(d, elem_ty, depth + 1)?);
            }
            d.heap.alloc_list(items).map_err(|_| SavedError::Memory)
        }
        TypeKind::Set => {
            let count = d.read_u32()? as u64;
            if count > MO_LIMIT_COLLECTION_SIZE
                || count > u64::from(d.node_limit) - u64::from(d.nodes)
            {
                return Err(SavedError::Invalid);
            }
            let elem_ty = t.parameters[0];
            let mut set = MoSet::new(elem_ty);
            for _ in 0..count {
                let item = decode_inner(d, elem_ty, depth + 1)?;
                set.add(d.types, d.heap, item)
                    .map_err(|_| SavedError::Memory)?;
            }
            if set.len() as u64 != count {
                return Err(SavedError::Invalid);
            }
            d.heap.alloc_set(set).map_err(|_| SavedError::Memory)
        }
        TypeKind::Map => {
            let count = d.read_u32()? as u64;
            let cells = count.saturating_mul(2);
            if count > MO_LIMIT_COLLECTION_SIZE
                || cells > u64::from(d.node_limit) - u64::from(d.nodes)
            {
                return Err(SavedError::Invalid);
            }
            let key_ty = t.parameters[0];
            let val_ty = t.parameters[1];
            let mut map = MoMap::new(key_ty, val_ty);
            for _ in 0..count {
                let k = decode_inner(d, key_ty, depth + 1)?;
                let v = decode_inner(d, val_ty, depth + 1)?;
                map.set(d.types, d.heap, k, v)
                    .map_err(|_| SavedError::Memory)?;
            }
            if map.len() as u64 != count {
                return Err(SavedError::Invalid);
            }
            d.heap.alloc_map(map).map_err(|_| SavedError::Memory)
        }
        TypeKind::Record => {
            let count = d.read_u32()? as usize;
            if count != t.fields.len()
                || (count as u64) > u64::from(d.node_limit) - u64::from(d.nodes)
            {
                return Err(SavedError::Invalid);
            }
            let mut fields = Vec::with_capacity(count);
            for f in &t.fields {
                fields.push(decode_inner(d, f.ty, depth + 1)?);
            }
            let layout = d.types.find_record_layout(ty).ok_or(SavedError::Invalid)?;
            d.heap
                .construct(d.types, layout, fields)
                .map_err(|_| SavedError::Memory)
        }
        TypeKind::Tuple => {
            let count = d.read_u32()? as usize;
            if count != t.parameters.len()
                || (count as u64) > u64::from(d.node_limit) - u64::from(d.nodes)
            {
                return Err(SavedError::Invalid);
            }
            let mut fields = Vec::with_capacity(count);
            for &param_ty in &t.parameters {
                fields.push(decode_inner(d, param_ty, depth + 1)?);
            }
            let layout = d.types.find_tuple_layout(ty).ok_or(SavedError::Invalid)?;
            d.heap
                .construct(d.types, layout, fields)
                .map_err(|_| SavedError::Memory)
        }
        TypeKind::Choice => {
            let tag = d.read_u32()?;
            if (tag as usize) >= t.cases.len() {
                return Err(SavedError::Invalid);
            }
            let case = &t.cases[tag as usize];
            let count = d.read_u32()? as usize;
            if count != case.fields.len()
                || (count as u64) > u64::from(d.node_limit) - u64::from(d.nodes)
            {
                return Err(SavedError::Invalid);
            }
            let mut fields = Vec::with_capacity(count);
            for f in &case.fields {
                fields.push(decode_inner(d, f.ty, depth + 1)?);
            }
            d.heap
                .make_case(d.types, ty, tag, fields)
                .map_err(|_| SavedError::Memory)
        }
        TypeKind::Capability if d.allow_process_handles => match t.capability {
            Some(Capability::Pid) => {
                let mailbox_id = d.read_u64()?;
                let owner_pid = d.read_u64()?;
                let scheduler_id = d.read_u64()?;
                d.heap
                    .alloc_capability(
                        Capability::Pid,
                        ty,
                        Rc::new(ProcessPid {
                            mailbox_id,
                            owner_pid,
                            scheduler_id,
                        }),
                    )
                    .map_err(|_| SavedError::Memory)
            }
            Some(kind @ (Capability::MonitorRef | Capability::ProcessId)) => {
                let id = d.read_u64()?;
                d.heap
                    .alloc_capability(kind, ty, Rc::new(id))
                    .map_err(|_| SavedError::Memory)
            }
            _ => Err(SavedError::Invalid),
        },
        TypeKind::Function | TypeKind::Env | TypeKind::Capability => Err(SavedError::Invalid),
    }
}

pub fn decode_message(
    heap: &Heap,
    types: &TypeTable,
    ty: u32,
    bytes: &[u8],
) -> Result<Value, SavedError> {
    if bytes.len() < 8 || &bytes[..4] != MESSAGE_MAGIC {
        return Err(SavedError::Invalid);
    }
    let mut d = Decoder {
        heap,
        types,
        bytes,
        pos: 4,
        nodes: 0,
        node_limit: MO_LIMIT_SAVED_NODES as u32,
        allow_process_handles: true,
    };
    if d.read_u32()? != ty {
        return Err(SavedError::Invalid);
    }
    let val = decode_inner(&mut d, ty, 0)?;
    if d.pos != bytes.len() {
        return Err(SavedError::Invalid);
    }
    Ok(val)
}

pub fn decode_process_message(
    heap: &Heap,
    types: &TypeTable,
    ty: u32,
    bytes: &[u8],
) -> Result<Value, SavedError> {
    if bytes.len() < 9 || &bytes[..5] != PROCESS_MESSAGE_MAGIC {
        return Err(SavedError::Invalid);
    }
    let mut d = Decoder {
        heap,
        types,
        bytes,
        pos: 5,
        nodes: 0,
        node_limit: MO_LIMIT_SAVED_NODES as u32,
        allow_process_handles: true,
    };
    let shape_len = d.read_u32()? as usize;
    let shape_bytes = d.read_slice(shape_len)?;
    let mut expected_shape = Vec::new();
    write_process_schema(types, ty, &mut expected_shape)?;
    if expected_shape.as_slice() != shape_bytes {
        return Err(SavedError::Invalid);
    }
    let val = decode_inner(&mut d, ty, 0)?;
    if d.pos != bytes.len() {
        return Err(SavedError::Invalid);
    }
    Ok(val)
}

pub fn decode_value_budget(
    heap: &Heap,
    types: &TypeTable,
    ty: u32,
    bytes: &[u8],
    name_overrides: Option<&[Option<&str>]>,
    byte_limit: usize,
    node_limit: u32,
) -> Result<(Value, u32), SavedError> {
    if bytes.len() > byte_limit || bytes.len() < 9 || &bytes[..5] != SAVED_MAGIC {
        return Err(SavedError::Invalid);
    }
    let mut d = Decoder {
        heap,
        types,
        bytes,
        pos: 5,
        nodes: 0,
        node_limit,
        allow_process_handles: false,
    };
    let shape_len = d.read_u32()? as usize;
    let shape_bytes = d.read_slice(shape_len)?;
    let mut expected_shape = Vec::new();
    write_schema_with_overrides(types, ty, name_overrides, &mut expected_shape)?;
    if expected_shape.as_slice() != shape_bytes {
        return Err(SavedError::Invalid);
    }
    let val = decode_inner(&mut d, ty, 0)?;
    if d.pos != bytes.len() {
        return Err(SavedError::Invalid);
    }
    Ok((val, d.nodes))
}

pub fn decode_value(
    heap: &Heap,
    types: &TypeTable,
    ty: u32,
    bytes: &[u8],
) -> Result<Value, SavedError> {
    let (val, _) = decode_value_budget(
        heap,
        types,
        ty,
        bytes,
        None,
        MO_LIMIT_SAVED_BYTES as usize,
        MO_LIMIT_SAVED_NODES as u32,
    )?;
    Ok(val)
}

pub fn copy_saved(
    types: &TypeTable,
    to_heap: &Heap,
    ty: u32,
    val: &Value,
) -> Result<(Value, usize), SavedError> {
    let mut bytes = Vec::new();
    encode_value(types, ty, val, &mut bytes)?;
    let encoded_len = bytes.len();
    let decoded = decode_value(to_heap, types, ty, &bytes).map_err(|_| SavedError::Memory)?;
    Ok((decoded, encoded_len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::equal::value_equal;
    use mo_bytecode::{LayoutDef, LayoutKind, NO_INDEX, TypeCase, TypeDef, TypeField};

    fn base_type(kind: TypeKind) -> TypeDef {
        TypeDef {
            kind,
            parameters: Vec::new(),
            result: NO_INDEX,
            function: NO_INDEX,
            capability: None,
            name_idx: None,
            name: None,
            fields: Vec::new(),
            cases: Vec::new(),
            is_reference: false,
            has_fields: false,
        }
    }

    #[test]
    fn compact_and_spilled_scalars_keep_the_saved_wire_bytes() {
        let types = TypeTable::finish(
            vec![base_type(TypeKind::Decimal), base_type(TypeKind::Range)],
            Vec::new(),
        )
        .unwrap();
        let heap = Heap::new(4096);
        for decimal in [i128::from(i64::MIN) - 1, -1, 0, i128::from(i64::MAX) + 1] {
            let mut saved = Vec::new();
            encode_value(&types, 0, &heap.decimal(decimal).unwrap(), &mut saved).unwrap();
            assert_eq!(&saved[..5], b"MOSV\x01");
            assert!(saved.ends_with(&decimal.to_le_bytes()));
            assert_eq!(
                decode_value(&heap, &types, 0, &saved).unwrap().as_decimal(),
                decimal
            );
        }
        for (start, end) in [(-1i64, 23i64), (i64::MIN, i64::MAX)] {
            let mut saved = Vec::new();
            encode_value(&types, 1, &heap.range(start, end).unwrap(), &mut saved).unwrap();
            assert_eq!(&saved[..5], b"MOSV\x01");
            assert_eq!(
                &saved[saved.len() - 16..saved.len() - 8],
                &start.to_le_bytes()
            );
            assert!(saved.ends_with(&end.to_le_bytes()));
            assert_eq!(
                decode_value(&heap, &types, 1, &saved).unwrap().as_range(),
                (start, end)
            );
        }
    }

    #[test]
    fn saved_codec_round_trips_scalars_collections_records_and_choices() {
        let mut items = vec![
            base_type(TypeKind::Unit),
            base_type(TypeKind::Bool),
            base_type(TypeKind::Byte),
            base_type(TypeKind::Int),
            base_type(TypeKind::Float),
            base_type(TypeKind::Char),
            base_type(TypeKind::Time),
            base_type(TypeKind::Duration),
            base_type(TypeKind::Decimal),
            base_type(TypeKind::Range),
            base_type(TypeKind::Text),
            base_type(TypeKind::Bytes),
            base_type(TypeKind::BigInt),
        ];
        let mut list_int = base_type(TypeKind::List);
        list_int.parameters = vec![3];
        items.push(list_int);

        let mut map_ti = base_type(TypeKind::Map);
        map_ti.parameters = vec![10, 3];
        items.push(map_ti);

        let mut opt_text = base_type(TypeKind::Choice);
        opt_text.name = Some("Option".into());
        opt_text.has_fields = true;
        opt_text.cases = vec![
            TypeCase {
                name_idx: 0,
                name: "None".into(),
                fields: vec![],
                unnamed: false,
            },
            TypeCase {
                name_idx: 1,
                name: "Some".into(),
                fields: vec![TypeField {
                    name_idx: None,
                    name: None,
                    ty: 10,
                }],
                unnamed: true,
            },
        ];
        items.push(opt_text);

        let mut rec = base_type(TypeKind::Record);
        rec.name = Some("State".into());
        rec.fields = vec![
            TypeField {
                name_idx: None,
                name: Some("n".into()),
                ty: 3,
            },
            TypeField {
                name_idx: None,
                name: Some("m".into()),
                ty: 14,
            },
            TypeField {
                name_idx: None,
                name: Some("o".into()),
                ty: 15,
            },
        ];
        items.push(rec);

        let layouts = vec![LayoutDef {
            kind: LayoutKind::Record,
            ty: 16,
            case_index: 0,
            function: NO_INDEX,
            fields: vec![3, 14, 15],
        }];
        let types = TypeTable::finish(items, layouts).unwrap();
        let heap = Heap::new(16 << 20);

        let mut m = MoMap::new(10, 3);
        m.set(
            &types,
            &heap,
            heap.alloc_text("a".into()).unwrap(),
            Value::Int(1),
        )
        .unwrap();
        m.set(
            &types,
            &heap,
            heap.alloc_text("b".into()).unwrap(),
            Value::Int(2),
        )
        .unwrap();
        let mv = heap.alloc_map(m).unwrap();
        let ov = heap
            .make_option(&types, 15, Some(heap.alloc_text("hi".into()).unwrap()))
            .unwrap();
        let state = heap
            .construct(&types, 0, vec![Value::Int(42), mv, ov])
            .unwrap();

        let mut encoded = Vec::new();
        let unshared = encode_value_unshared(&types, 16, &state, &mut encoded).unwrap();
        assert!(unshared);
        assert_eq!(&encoded[..5], b"MOSV\x01");

        let heap2 = Heap::new(16 << 20);
        let decoded = decode_value(&heap2, &types, 16, &encoded).unwrap();
        assert!(value_equal(&types, heap2.hash_key(), 16, &state, &decoded));

        let mut bad = encoded.clone();
        bad.push(0);
        assert_eq!(
            decode_value(&heap2, &types, 16, &bad).err(),
            Some(SavedError::Invalid)
        );

        let s = heap.alloc_text("shared".into()).unwrap();
        let mut pair_list_ty = vec![base_type(TypeKind::Text)];
        let mut lt = base_type(TypeKind::List);
        lt.parameters = vec![0];
        pair_list_ty.push(lt);
        let types2 = TypeTable::finish(pair_list_ty, Vec::new()).unwrap();
        let shared_list = heap.alloc_list(VecDeque::from([s.clone(), s])).unwrap();
        let mut buf2 = Vec::new();
        assert!(!encode_value_unshared(&types2, 1, &shared_list, &mut buf2).unwrap());
    }

    #[test]
    fn saved_codec_enforces_depth_and_scalar_validation() {
        let mut items = vec![base_type(TypeKind::Bool), base_type(TypeKind::Decimal)];
        let mut node = base_type(TypeKind::Choice);
        node.name = Some("Node".into());
        node.has_fields = true;
        node.cases = vec![
            TypeCase {
                name_idx: 0,
                name: "End".into(),
                fields: vec![],
                unnamed: false,
            },
            TypeCase {
                name_idx: 1,
                name: "Wrap".into(),
                fields: vec![TypeField {
                    name_idx: None,
                    name: None,
                    ty: 2,
                }],
                unnamed: true,
            },
        ];
        items.push(node);
        let layouts = vec![LayoutDef {
            kind: LayoutKind::Case,
            ty: 2,
            case_index: 1,
            function: NO_INDEX,
            fields: vec![2],
        }];
        let types = TypeTable::finish(items, layouts).unwrap();
        let heap = Heap::new(16 << 20);

        let mut cur = heap.make_case(&types, 2, 0, vec![]).unwrap();
        for _ in 0..128 {
            cur = heap.make_case(&types, 2, 1, vec![cur]).unwrap();
        }
        let mut out = Vec::new();
        assert_eq!(
            encode_value(&types, 2, &cur, &mut out),
            Err(SavedError::Depth)
        );

        let mut bool_bytes = Vec::new();
        encode_value(&types, 0, &Value::Bool(true), &mut bool_bytes).unwrap();
        *bool_bytes.last_mut().unwrap() = 2;
        assert_eq!(
            decode_value(&heap, &types, 0, &bool_bytes).err(),
            Some(SavedError::Invalid)
        );

        let mut dec_bytes = Vec::new();
        encode_value(&types, 1, &Value::DecimalSmall(0), &mut dec_bytes).unwrap();
        let len = dec_bytes.len();
        dec_bytes[len - 16..].copy_from_slice(&(1u128 << 127).to_le_bytes());
        assert_eq!(
            decode_value(&heap, &types, 1, &dec_bytes).err(),
            Some(SavedError::Invalid)
        );
    }

    #[test]
    fn process_messages_round_trip_handles_while_saved_state_refuses_them() {
        let mut pid_ty = base_type(TypeKind::Capability);
        pid_ty.capability = Some(Capability::Pid);
        pid_ty.parameters = vec![0];
        let mut mon_ty = base_type(TypeKind::Capability);
        mon_ty.capability = Some(Capability::MonitorRef);
        let mut id_ty = base_type(TypeKind::Capability);
        id_ty.capability = Some(Capability::ProcessId);
        let mut files_ty = base_type(TypeKind::Capability);
        files_ty.capability = Some(Capability::Files);
        let mut tuple_ty = base_type(TypeKind::Tuple);
        tuple_ty.parameters = vec![1, 2, 3, 5];
        let types = TypeTable::finish(
            vec![
                base_type(TypeKind::Int),
                pid_ty,
                mon_ty,
                id_ty,
                files_ty,
                base_type(TypeKind::Text),
                tuple_ty,
            ],
            vec![LayoutDef {
                kind: LayoutKind::Tuple,
                ty: 6,
                case_index: NO_INDEX,
                function: NO_INDEX,
                fields: vec![1, 2, 3, 5],
            }],
        )
        .unwrap();

        let heap_a = Heap::new(1 << 20);
        let heap_b = Heap::new(1 << 20);
        let pid_val = heap_a
            .alloc_capability(
                Capability::Pid,
                1,
                Rc::new(ProcessPid {
                    mailbox_id: 7,
                    owner_pid: 3,
                    scheduler_id: 11,
                }),
            )
            .unwrap();
        let mon_val = heap_a
            .alloc_capability(Capability::MonitorRef, 2, Rc::new(99u64))
            .unwrap();
        let id_val = heap_a
            .alloc_capability(Capability::ProcessId, 3, Rc::new(42u64))
            .unwrap();
        let text_val = heap_a.alloc_text("hello".to_string()).unwrap();
        let tuple_val = heap_a
            .construct(&types, 0, vec![pid_val, mon_val, id_val, text_val])
            .unwrap();

        let mut saved_out = Vec::new();
        assert_eq!(
            encode_value(&types, 6, &tuple_val, &mut saved_out),
            Err(SavedError::Invalid)
        );

        let encoded = encode_message(&types, 6, &tuple_val, 4096).unwrap();
        let decoded = decode_message(&heap_b, &types, 6, &encoded).unwrap();
        let HeapObj::Tuple { fields, .. } = decoded.as_heap_ref().obj() else {
            unreachable!("expected tuple");
        };
        assert_eq!(
            fields[0].as_capability().inner.downcast_ref::<ProcessPid>(),
            Some(&ProcessPid {
                mailbox_id: 7,
                owner_pid: 3,
                scheduler_id: 11,
            })
        );
        assert_eq!(
            fields[1].as_capability().inner.downcast_ref::<u64>(),
            Some(&99)
        );
        assert_eq!(
            fields[2].as_capability().inner.downcast_ref::<u64>(),
            Some(&42)
        );
        assert_eq!(fields[3].as_text(), "hello");

        assert_eq!(
            encode_message(&types, 6, &tuple_val, 8),
            Err(SavedError::TooLarge)
        );
        let files_val = heap_a
            .alloc_capability(Capability::Files, 4, Rc::new(0u64))
            .unwrap();
        assert_eq!(
            encode_message(&types, 4, &files_val, 4096),
            Err(SavedError::Invalid)
        );
    }

    #[test]
    fn cross_generation_process_schema_round_trips_across_different_type_tables() {
        let mut pid_a = base_type(TypeKind::Capability);
        pid_a.capability = Some(Capability::Pid);
        pid_a.parameters = vec![0];
        let mut mon_a = base_type(TypeKind::Capability);
        mon_a.capability = Some(Capability::MonitorRef);
        let mut id_a = base_type(TypeKind::Capability);
        id_a.capability = Some(Capability::ProcessId);
        let mut rec_a = base_type(TypeKind::Record);
        rec_a.name = Some("Msg".into());
        rec_a.fields = vec![
            TypeField {
                name_idx: None,
                name: Some("reply".into()),
                ty: 1,
            },
            TypeField {
                name_idx: None,
                name: Some("mon".into()),
                ty: 2,
            },
            TypeField {
                name_idx: None,
                name: Some("who".into()),
                ty: 3,
            },
            TypeField {
                name_idx: None,
                name: Some("body".into()),
                ty: 4,
            },
        ];
        let types_a = TypeTable::finish(
            vec![
                base_type(TypeKind::Int),
                pid_a,
                mon_a,
                id_a,
                base_type(TypeKind::Text),
                rec_a,
            ],
            vec![LayoutDef {
                kind: LayoutKind::Record,
                ty: 5,
                case_index: 0,
                function: NO_INDEX,
                fields: vec![1, 2, 3, 4],
            }],
        )
        .unwrap();

        let mut pid_b = base_type(TypeKind::Capability);
        pid_b.capability = Some(Capability::Pid);
        pid_b.parameters = vec![2];
        let mut mon_b = base_type(TypeKind::Capability);
        mon_b.capability = Some(Capability::MonitorRef);
        let mut id_b = base_type(TypeKind::Capability);
        id_b.capability = Some(Capability::ProcessId);
        let mut rec_b = base_type(TypeKind::Record);
        rec_b.name = Some("Msg".into());
        rec_b.fields = vec![
            TypeField {
                name_idx: None,
                name: Some("reply".into()),
                ty: 5,
            },
            TypeField {
                name_idx: None,
                name: Some("mon".into()),
                ty: 4,
            },
            TypeField {
                name_idx: None,
                name: Some("who".into()),
                ty: 3,
            },
            TypeField {
                name_idx: None,
                name: Some("body".into()),
                ty: 1,
            },
        ];
        let mut rec_mismatch = base_type(TypeKind::Record);
        rec_mismatch.name = Some("Msg".into());
        rec_mismatch.fields = vec![
            TypeField {
                name_idx: None,
                name: Some("reply".into()),
                ty: 5,
            },
            TypeField {
                name_idx: None,
                name: Some("mon".into()),
                ty: 4,
            },
            TypeField {
                name_idx: None,
                name: Some("who".into()),
                ty: 3,
            },
            TypeField {
                name_idx: None,
                name: Some("other".into()),
                ty: 1,
            },
        ];
        let mut pid_wrong_elem = base_type(TypeKind::Capability);
        pid_wrong_elem.capability = Some(Capability::Pid);
        pid_wrong_elem.parameters = vec![1];
        let types_b = TypeTable::finish(
            vec![
                base_type(TypeKind::Bool),
                base_type(TypeKind::Text),
                base_type(TypeKind::Int),
                id_b,
                mon_b,
                pid_b,
                rec_b,
                rec_mismatch,
                pid_wrong_elem,
            ],
            vec![
                LayoutDef {
                    kind: LayoutKind::Record,
                    ty: 6,
                    case_index: 0,
                    function: NO_INDEX,
                    fields: vec![5, 4, 3, 1],
                },
                LayoutDef {
                    kind: LayoutKind::Record,
                    ty: 7,
                    case_index: 0,
                    function: NO_INDEX,
                    fields: vec![5, 4, 3, 1],
                },
            ],
        )
        .unwrap();

        let mut schema_a = Vec::new();
        let mut schema_b = Vec::new();
        write_process_schema(&types_a, 5, &mut schema_a).unwrap();
        write_process_schema(&types_b, 6, &mut schema_b).unwrap();
        assert_eq!(schema_a, schema_b);

        let mut schema_pid_a = Vec::new();
        let mut schema_pid_wrong = Vec::new();
        write_process_schema(&types_a, 1, &mut schema_pid_a).unwrap();
        write_process_schema(&types_b, 8, &mut schema_pid_wrong).unwrap();
        assert_ne!(schema_pid_a, schema_pid_wrong);

        let heap_a = Heap::new(1 << 20);
        let heap_b = Heap::new(1 << 20);
        let pid_val = heap_a
            .alloc_capability(
                Capability::Pid,
                1,
                Rc::new(ProcessPid {
                    mailbox_id: 9,
                    owner_pid: 4,
                    scheduler_id: 1,
                }),
            )
            .unwrap();
        let mon_val = heap_a
            .alloc_capability(Capability::MonitorRef, 2, Rc::new(77u64))
            .unwrap();
        let id_val = heap_a
            .alloc_capability(Capability::ProcessId, 3, Rc::new(12u64))
            .unwrap();
        let body_val = heap_a.alloc_text("cross-gen".to_string()).unwrap();
        let msg_val = heap_a
            .construct(&types_a, 0, vec![pid_val, mon_val, id_val, body_val])
            .unwrap();

        let wire = encode_process_message(&types_a, 5, &msg_val, 4096).unwrap();
        assert_eq!(&wire[..5], b"MOPM\x01");
        check_process_message_schema(&wire, &schema_b).unwrap();

        let decoded = decode_process_message(&heap_b, &types_b, 6, &wire).unwrap();
        let HeapObj::Record { fields, .. } = decoded.as_heap_ref().obj() else {
            unreachable!("expected record");
        };
        assert_eq!(fields[0].as_capability().type_idx, 5);
        assert_eq!(
            fields[0].as_capability().inner.downcast_ref::<ProcessPid>(),
            Some(&ProcessPid {
                mailbox_id: 9,
                owner_pid: 4,
                scheduler_id: 1,
            })
        );
        assert_eq!(fields[1].as_capability().type_idx, 4);
        assert_eq!(fields[2].as_capability().type_idx, 3);
        assert_eq!(fields[3].as_text(), "cross-gen");

        assert_eq!(
            decode_process_message(&heap_b, &types_b, 7, &wire).err(),
            Some(SavedError::Invalid)
        );

        let same_gen = encode_message(&types_a, 5, &msg_val, 4096).unwrap();
        let retagged = retag_message_type(&same_gen, 5, 6).unwrap();
        let decoded_retagged = decode_message(&heap_b, &types_b, 6, &retagged).unwrap();
        let HeapObj::Record { fields: rf, .. } = decoded_retagged.as_heap_ref().obj() else {
            unreachable!("expected record");
        };
        assert_eq!(rf[3].as_text(), "cross-gen");
        assert_eq!(
            retag_message_type(&same_gen, 99, 6),
            Err(SavedError::Invalid)
        );
    }
}
