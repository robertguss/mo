//! Time-travel debugging support: step-pause snapshots and structured value inspection
//! for `mo rewind FILE.motrace`.

use mo_bytecode::TypeKind;
use mo_bytecode::types::TypeTable;
use mo_heap::hash::inline_payload_to_value;
use mo_heap::print::value_print_bounded;
use mo_heap::{HeapObj, ReuseToken, Value};

use crate::{Defect, ExecCtx, Outcome, RegState, VmStack};

pub struct VmCheckpoint {
    pub(crate) stack: VmStack,
    pub(crate) stack_bytes: usize,
    pub(crate) step: u64,
    pub(crate) cursor: usize,
    pub(crate) entry_fn: u32,
    pub(crate) checksum: u64,
}

impl VmCheckpoint {
    pub(crate) fn clone_stack(stack: &VmStack) -> VmStack {
        VmStack {
            frames: stack.frames.clone(),
            regs: stack
                .regs
                .iter()
                .map(|register| match register {
                    Some(Value::Token(token)) => Some(Value::Token(ReuseToken {
                        layout: token.layout,
                        slot: None,
                    })),
                    other => other.clone(),
                })
                .collect(),
            states: stack.states.clone(),
            scratch_args: Vec::new(),
        }
    }
}

pub enum RewindEntry<'a> {
    Main(u32),
    Call(u32, Vec<Value>),
    Checkpoint(&'a VmCheckpoint),
}

pub struct RewindValue {
    pub ty: u32,
    pub value: Value,
    pub hash_key: [u64; 2],
}

pub struct RewindRun {
    pub outcome: Outcome,
    pub step: u64,
    pub snapshot: Option<StepSnapshot>,
    pub inspected: Option<InspectedValue>,
    pub value: Option<RewindValue>,
    pub checkpoint: Option<VmCheckpoint>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindFrame {
    pub function: u32,
    pub function_name: String,
    pub pc: u32,
    pub span: Option<(String, u32, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindLocal {
    pub name: String,
    pub value: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepSnapshot {
    pub step: u64,
    pub function_idx: u32,
    pub function_name: String,
    pub pc: u32,
    pub span: Option<(String, u32, u32)>,
    pub frames: Vec<RewindFrame>,
    pub locals: Vec<RewindLocal>,
    pub host_events_consumed: usize,
    pub finished: bool,
    pub outcome: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectedValue {
    pub path: String,
    pub kind: String,
    pub summary: String,
    pub fields: Vec<(String, String)>,
    pub items: Vec<String>,
}

fn span_for(
    file: &mo_bytecode::BytecodeFile,
    function: u32,
    pc: u32,
) -> Option<(String, u32, u32)> {
    let (file_idx, start, end) = file.find_span(function, pc)?;
    let name = String::from_utf8_lossy(&file.files[file_idx as usize]).into_owned();
    Some((name, start, end))
}

impl ExecCtx<'_, '_, '_> {
    pub(crate) fn capture_snapshot(
        &self,
        step: u64,
        finished: bool,
        outcome: Option<String>,
    ) -> StepSnapshot {
        let frames: Vec<RewindFrame> = self
            .stack
            .frames
            .iter()
            .rev()
            .map(|f| RewindFrame {
                function: f.function,
                function_name: self.file.function_name(f.function).to_string(),
                pc: f.pc,
                span: span_for(self.file, f.function, f.pc),
            })
            .collect();

        let mut locals: Vec<RewindLocal> = Vec::new();
        let mut generation: Vec<(String, u32)> = Vec::new();
        if let Some(top) = self.stack.frames.last() {
            let fn_def = &self.file.functions[top.function as usize];
            let dbg = &self.file.debug[top.function as usize];
            if !dbg.names.is_empty()
                && let Ok(readable) = self.file.registers_readable(top.function, top.pc)
            {
                for rn in &dbg.names {
                    let reg = rn.reg as usize;
                    if rn.code_start <= top.pc
                        && top.pc < rn.code_end
                        && readable.get(reg).copied().unwrap_or(false)
                        && reg < top.reg_count
                        && matches!(
                            self.stack.states[top.base + reg],
                            RegState::Value | RegState::Borrowed | RegState::Owned
                        )
                        && let Some(val) = &self.stack.regs[top.base + reg]
                    {
                        let ty = fn_def.register_types[reg];
                        let (rendered, truncated) =
                            crate::format_defect_variable(&self.file.types, ty, val);
                        let name = self.file.string(rn.name).to_string();
                        let pos = generation.iter().position(|(n, _)| *n == name);
                        match pos {
                            Some(idx) => {
                                if rn.code_start >= generation[idx].1 {
                                    generation[idx].1 = rn.code_start;
                                    locals[idx] = RewindLocal {
                                        name,
                                        value: rendered,
                                        truncated,
                                    };
                                }
                            }
                            None => {
                                generation.push((name.clone(), rn.code_start));
                                locals.push(RewindLocal {
                                    name,
                                    value: rendered,
                                    truncated,
                                });
                            }
                        }
                    }
                }
            }
        }

        let (function_idx, function_name, pc, span) = match self.stack.frames.last() {
            Some(top) => (
                top.function,
                self.file.function_name(top.function).to_string(),
                top.pc,
                span_for(self.file, top.function, top.pc),
            ),
            None => (0, String::new(), 0, None),
        };

        StepSnapshot {
            step,
            function_idx,
            function_name,
            pc,
            span,
            frames,
            locals,
            host_events_consumed: 0,
            finished,
            outcome,
        }
    }

    pub(crate) fn capture_inspect(&self) -> Option<InspectedValue> {
        let (name, path) = self.inspect_target.as_ref()?;
        let raw = self.capture_local(name)?;
        inspect_value_path(&self.file.types, raw.ty, &raw.value, path.as_deref()).ok()
    }

    pub(crate) fn capture_local(&self, name: &str) -> Option<RewindValue> {
        let top = self.stack.frames.last()?;
        let fn_def = &self.file.functions[top.function as usize];
        let dbg = &self.file.debug[top.function as usize];
        let readable = self.file.registers_readable(top.function, top.pc).ok()?;
        let mut found = None;
        let mut best_start = 0u32;
        for rn in &dbg.names {
            let reg = rn.reg as usize;
            if self.file.string(rn.name) == name
                && rn.code_start <= top.pc
                && top.pc < rn.code_end
                && readable.get(reg).copied().unwrap_or(false)
                && reg < top.reg_count
                && let Some(val) = &self.stack.regs[top.base + reg]
                && (found.is_none() || rn.code_start >= best_start)
            {
                best_start = rn.code_start;
                let ty = fn_def.register_types[reg];
                found = Some((ty, val.clone()));
            }
        }
        let (ty, value) = found?;
        Some(RewindValue {
            ty,
            value,
            hash_key: self.heap.hash_key(),
        })
    }
}

/// Builds a finished-state snapshot from a defect (frames and variables it already carries).
pub fn snapshot_from_defect(
    file: &mo_bytecode::BytecodeFile,
    step: u64,
    defect: &Defect,
    outcome: String,
) -> StepSnapshot {
    let frames: Vec<RewindFrame> = defect
        .frames
        .iter()
        .map(|f| RewindFrame {
            function: f.function,
            function_name: file.function_name(f.function).to_string(),
            pc: f.pc,
            span: f.span.map(|(file_idx, start, end)| {
                (
                    String::from_utf8_lossy(&file.files[file_idx as usize]).into_owned(),
                    start,
                    end,
                )
            }),
        })
        .collect();
    let mut locals: Vec<RewindLocal> = Vec::new();
    for v in &defect.variables {
        match locals
            .iter_mut()
            .find(|l: &&mut RewindLocal| l.name == v.name)
        {
            Some(existing) => {
                existing.value = v.value.clone();
                existing.truncated = v.truncated;
            }
            None => locals.push(RewindLocal {
                name: v.name.clone(),
                value: v.value.clone(),
                truncated: v.truncated,
            }),
        }
    }
    let (function_idx, function_name, pc, span) = match frames.first() {
        Some(f) => (f.function, f.function_name.clone(), f.pc, f.span.clone()),
        None => (0, String::new(), 0, None),
    };
    StepSnapshot {
        step,
        function_idx,
        function_name,
        pc,
        span,
        frames,
        locals,
        host_events_consumed: 0,
        finished: true,
        outcome: Some(outcome),
    }
}

fn kind_name(types: &TypeTable, ty: u32) -> String {
    let def = types.get(ty);
    match &def.name {
        Some(n) => n.clone(),
        None => format!("{:?}", def.kind),
    }
}

fn render(types: &TypeTable, ty: u32, val: &Value) -> String {
    value_print_bounded(types, ty, val, true, 2048).unwrap_or_else(|| "<large value>".to_string())
}

fn summarize(
    types: &TypeTable,
    ty: u32,
    val: &Value,
    path: &str,
) -> Result<InspectedValue, String> {
    let def = types.get(ty);
    let kind = kind_name(types, ty);
    let summary = render(types, ty, val);
    let mut fields = Vec::new();
    let mut items = Vec::new();
    match def.kind {
        TypeKind::Record => {
            if let HeapObj::Record { fields: vals, .. } = val.as_heap_ref().obj() {
                for (fdef, fval) in def.fields.iter().zip(vals.iter()) {
                    let label = fdef.name.clone().unwrap_or_else(|| "?".to_string());
                    fields.push((label, render(types, fdef.ty, fval)));
                }
            }
        }
        TypeKind::Tuple => {
            if let HeapObj::Tuple { fields: vals, .. } = val.as_heap_ref().obj() {
                for (fty, fval) in def.parameters.iter().zip(vals.iter()) {
                    items.push(render(types, *fty, fval));
                }
            }
        }
        TypeKind::List => {
            if let HeapObj::List(vals) = val.as_heap_ref().obj() {
                let elem_ty = def.parameters.first().copied().unwrap_or(0);
                for v in vals.iter().take(64) {
                    items.push(render(types, elem_ty, v));
                }
            }
        }
        TypeKind::Choice => {
            let tag = match val {
                Value::ChoiceInline { tag, .. } | Value::ChoiceRef { tag, .. } => Some(*tag),
                _ => None,
            };
            if let Some(tag) = tag
                && let Some(case) = def.cases.get(tag as usize)
            {
                if def.cases.len() == 1 {
                    if let Ok(vals) = case_values(types, ty, val, tag) {
                        for (fdef, fval) in case.fields.iter().zip(vals.iter()) {
                            let label = fdef.name.clone().unwrap_or_else(|| "?".to_string());
                            fields.push((label, render(types, fdef.ty, fval)));
                        }
                    }
                } else {
                    fields.push(("tag".to_string(), case.name.clone()));
                }
            }
        }
        _ => {}
    }
    Ok(InspectedValue {
        path: path.to_string(),
        kind,
        summary,
        fields,
        items,
    })
}

fn case_values(types: &TypeTable, ty: u32, val: &Value, tag: u32) -> Result<Vec<Value>, String> {
    let def = types.get(ty);
    let case = def
        .cases
        .get(tag as usize)
        .ok_or_else(|| "choice tag out of range".to_string())?;
    match types.case_shape(ty, tag) {
        mo_bytecode::CaseShape::Empty => Ok(Vec::new()),
        mo_bytecode::CaseShape::Inline => match val {
            Value::ChoiceInline { payload, .. } => {
                if case.fields.len() == 1 {
                    let fty = case.fields[0].ty;
                    Ok(vec![inline_payload_to_value(*payload, types.get(fty).kind)])
                } else {
                    Ok(Vec::new())
                }
            }
            _ => Err("inline case payload unavailable".to_string()),
        },
        mo_bytecode::CaseShape::Ref => match val {
            Value::ChoiceRef { payload, .. } => Ok(vec![Value::Ref(payload.clone())]),
            _ => Err("ref case payload unavailable".to_string()),
        },
        mo_bytecode::CaseShape::Boxed => match val {
            Value::ChoiceRef { payload, .. } => {
                if let HeapObj::CaseBlock { fields, .. } = payload.obj() {
                    Ok(fields.clone())
                } else {
                    Err("boxed case payload unavailable".to_string())
                }
            }
            _ => Err("boxed case payload unavailable".to_string()),
        },
    }
}

/// Resolves a dotted/indexed path (`a.b.c`, `items.0`, `map.key`) into a structured inspection.
pub fn inspect_value_path(
    types: &TypeTable,
    ty: u32,
    val: &Value,
    field_path: Option<&str>,
) -> Result<InspectedValue, String> {
    let mut cur_ty = ty;
    let mut cur_val = val.clone();
    let full_path = field_path.unwrap_or("").to_string();
    if let Some(path) = field_path {
        for segment in path.split('.') {
            if segment.is_empty() {
                return Err("empty path segment".to_string());
            }
            let def = types.get(cur_ty);
            match def.kind {
                TypeKind::Record => {
                    let idx = def
                        .fields
                        .iter()
                        .position(|f| f.name.as_deref() == Some(segment))
                        .ok_or_else(|| format!("record has no field {segment}"))?;
                    let vals = match val_ref_fields(&cur_val)? {
                        Some(v) => v,
                        None => return Err("record value unavailable".to_string()),
                    };
                    let fdef = &def.fields[idx];
                    cur_val = vals
                        .get(idx)
                        .cloned()
                        .ok_or_else(|| "record field out of range".to_string())?;
                    cur_ty = fdef.ty;
                }
                TypeKind::Tuple => {
                    let idx: usize = segment
                        .parse()
                        .map_err(|_| format!("tuple index must be numeric, got {segment}"))?;
                    let vals = match val_ref_fields(&cur_val)? {
                        Some(v) => v,
                        None => return Err("tuple value unavailable".to_string()),
                    };
                    let fty = def
                        .parameters
                        .get(idx)
                        .copied()
                        .ok_or_else(|| "tuple index out of range".to_string())?;
                    cur_val = vals
                        .get(idx)
                        .cloned()
                        .ok_or_else(|| "tuple index out of range".to_string())?;
                    cur_ty = fty;
                }
                TypeKind::List => {
                    let idx: usize = segment
                        .parse()
                        .map_err(|_| format!("list index must be numeric, got {segment}"))?;
                    let vals = match cur_val.as_heap_ref().obj() {
                        HeapObj::List(items) => items.clone(),
                        _ => return Err("list value unavailable".to_string()),
                    };
                    let elem_ty = def.parameters.first().copied().unwrap_or(0);
                    cur_val = vals
                        .get(idx)
                        .cloned()
                        .ok_or_else(|| "list index out of range".to_string())?;
                    cur_ty = elem_ty;
                }
                TypeKind::Map => {
                    let entries = match cur_val.as_heap_ref().obj() {
                        HeapObj::Map(map) => map
                            .iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect::<Vec<_>>(),
                        _ => return Err("map value unavailable".to_string()),
                    };
                    let key_ty = def.parameters.first().copied().unwrap_or(0);
                    let val_ty = def.parameters.get(1).copied().unwrap_or(0);
                    let mut found = None;
                    for (k, v) in entries {
                        if render(types, key_ty, &k) == segment
                            || render(types, key_ty, &k).trim_matches('"') == segment
                        {
                            found = Some(v);
                            break;
                        }
                    }
                    cur_val = found.ok_or_else(|| format!("map has no key {segment}"))?;
                    cur_ty = val_ty;
                }
                TypeKind::Choice => {
                    let tag = match &cur_val {
                        Value::ChoiceInline { tag, .. } | Value::ChoiceRef { tag, .. } => *tag,
                        _ => return Err("choice value unavailable".to_string()),
                    };
                    if segment == "tag" {
                        let case = def
                            .cases
                            .get(tag as usize)
                            .ok_or_else(|| "choice tag out of range".to_string())?;
                        return Ok(InspectedValue {
                            path: full_path.clone(),
                            kind: "tag".to_string(),
                            summary: case.name.clone(),
                            fields: Vec::new(),
                            items: Vec::new(),
                        });
                    }
                    let case = def
                        .cases
                        .get(tag as usize)
                        .ok_or_else(|| "choice tag out of range".to_string())?;
                    let idx = if case.unnamed {
                        segment.parse::<usize>().map_err(|_| {
                            format!("case payload index must be numeric, got {segment}")
                        })?
                    } else {
                        case.fields
                            .iter()
                            .position(|f| f.name.as_deref() == Some(segment))
                            .ok_or_else(|| format!("case {} has no field {segment}", case.name))?
                    };
                    let vals = case_values(types, cur_ty, &cur_val, tag)?;
                    let fty = case
                        .fields
                        .get(idx)
                        .map(|f| f.ty)
                        .ok_or_else(|| "case field out of range".to_string())?;
                    cur_val = vals
                        .get(idx)
                        .cloned()
                        .ok_or_else(|| "case field out of range".to_string())?;
                    cur_ty = fty;
                }
                other => {
                    return Err(format!(
                        "cannot navigate into {other:?} with segment {segment}"
                    ));
                }
            }
        }
    }
    let display_path = match field_path {
        Some(p) if !p.is_empty() => p.to_string(),
        _ => String::new(),
    };
    summarize(types, cur_ty, &cur_val, &display_path)
}

fn val_ref_fields(val: &Value) -> Result<Option<Vec<Value>>, String> {
    match val.as_heap_ref().obj() {
        HeapObj::Record { fields, .. } | HeapObj::Tuple { fields, .. } => Ok(Some(fields.clone())),
        HeapObj::CaseBlock { fields, .. } => Ok(Some(fields.clone())),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mo_heap::Heap;

    #[test]
    fn checkpoint_reuse_token_keeps_layout_without_sharing_slot() -> Result<(), mo_heap::HeapError>
    {
        let heap = Heap::new(1024);
        let value = heap.alloc_text("checkpoint".into())?;
        let token = ReuseToken {
            layout: 42,
            slot: Some(value.as_heap_ref().clone()),
        };
        let stack = VmStack {
            frames: Vec::new(),
            regs: vec![Some(Value::Token(token))],
            states: vec![RegState::Token],
            scratch_args: Vec::new(),
        };
        let clone = VmCheckpoint::clone_stack(&stack);
        assert!(matches!(
            clone.regs.as_slice(),
            [Some(Value::Token(ReuseToken {
                layout: 42,
                slot: None
            }))]
        ));
        assert!(matches!(
            stack.regs.as_slice(),
            [Some(Value::Token(ReuseToken {
                layout: 42,
                slot: Some(_)
            }))]
        ));
        Ok(())
    }
}
