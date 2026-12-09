use std::cmp::Ordering;

use mo_bytecode::types::TypeTable;
use mo_bytecode::{ABILITY_EQUAL, ABILITY_ORDER, BigIntSign, CaseShape, TypeKind};

use crate::hamt::HamtHit;
use crate::hash::{inline_payload_to_value, value_hash};
use crate::{HeapObj, HeapRef, Value};

fn is_compound(kind: TypeKind) -> bool {
    matches!(
        kind,
        TypeKind::Tuple
            | TypeKind::Record
            | TypeKind::Choice
            | TypeKind::List
            | TypeKind::Map
            | TypeKind::Set
    )
}

fn scalar_compare(kind: TypeKind, a: &Value, b: &Value, order: bool) -> Option<Ordering> {
    match kind {
        TypeKind::Capability => Some(
            a.as_capability()
                .identity()
                .cmp(&b.as_capability().identity()),
        ),
        TypeKind::Unit => Some(Ordering::Equal),
        TypeKind::Bool => match (a, b) {
            (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
            _ => None,
        },
        TypeKind::Byte => match (a, b) {
            (Value::Byte(x), Value::Byte(y)) => Some(x.cmp(y)),
            _ => None,
        },
        TypeKind::Int | TypeKind::Time | TypeKind::Duration => {
            let x = match a {
                Value::Int(v) | Value::Time(v) | Value::Duration(v) => *v,
                _ => return None,
            };
            let y = match b {
                Value::Int(v) | Value::Time(v) | Value::Duration(v) => *v,
                _ => return None,
            };
            Some(x.cmp(&y))
        }
        TypeKind::Char => match (a, b) {
            (Value::Char(x), Value::Char(y)) => Some(x.cmp(y)),
            _ => None,
        },
        TypeKind::Decimal => Some(a.try_decimal()?.cmp(&b.try_decimal()?)),
        TypeKind::Float => match (a, b) {
            (Value::Float(x), Value::Float(y)) => {
                if x.is_nan() || y.is_nan() {
                    if order {
                        Some(match (x.is_nan(), y.is_nan()) {
                            (true, true) => Ordering::Equal,
                            (true, false) => Ordering::Greater,
                            (false, true) => Ordering::Less,
                            (false, false) => unreachable!(),
                        })
                    } else {
                        Some(Ordering::Greater)
                    }
                } else if x < y {
                    Some(Ordering::Less)
                } else if x > y {
                    Some(Ordering::Greater)
                } else {
                    Some(Ordering::Equal)
                }
            }
            _ => None,
        },
        TypeKind::Range => {
            if order {
                return None;
            }
            Some(if a.try_range()? == b.try_range()? {
                Ordering::Equal
            } else {
                Ordering::Greater
            })
        }
        TypeKind::Text => match (a, b) {
            (Value::Ref(rx), Value::Ref(ry)) => {
                if rx.ptr_eq(ry) {
                    return Some(Ordering::Equal);
                }
                match (rx.obj(), ry.obj()) {
                    (HeapObj::Text(sx), HeapObj::Text(sy)) => {
                        Some(sx.as_bytes().cmp(sy.as_bytes()))
                    }
                    _ => None,
                }
            }
            _ => None,
        },
        TypeKind::Bytes => match (a, b) {
            (Value::Ref(rx), Value::Ref(ry)) => {
                if rx.ptr_eq(ry) {
                    return Some(Ordering::Equal);
                }
                match (rx.obj(), ry.obj()) {
                    (HeapObj::Bytes(bx), HeapObj::Bytes(by)) => Some(bx.cmp(by)),
                    _ => None,
                }
            }
            _ => None,
        },
        TypeKind::BigInt => match (a, b) {
            (Value::Ref(rx), Value::Ref(ry)) => match (rx.obj(), ry.obj()) {
                (
                    HeapObj::BigInt {
                        sign: sx,
                        magnitude: mx,
                    },
                    HeapObj::BigInt {
                        sign: sy,
                        magnitude: my,
                    },
                ) => {
                    let sign_ord = |s: BigIntSign| -> i8 {
                        match s {
                            BigIntSign::Negative => -1,
                            BigIntSign::Zero => 0,
                            BigIntSign::Positive => 1,
                        }
                    };
                    let xs = sign_ord(*sx);
                    let ys = sign_ord(*sy);
                    if xs != ys {
                        return Some(xs.cmp(&ys));
                    }
                    if xs == 0 {
                        return Some(Ordering::Equal);
                    }
                    let mag_ord = mx
                        .len()
                        .cmp(&my.len())
                        .then_with(|| mx.iter().rev().cmp(my.iter().rev()));
                    Some(if xs < 0 { mag_ord.reverse() } else { mag_ord })
                }
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn extract_seq_children(types: &TypeTable, ty: u32, v: &Value) -> Vec<(u32, Value)> {
    let t = types.get(ty);
    match t.kind {
        TypeKind::Choice => match v {
            Value::ChoiceInline { tag: choice, bits } => {
                let tag = choice.tag();
                let c = &t.cases[tag as usize];
                if c.fields.len() == 1 {
                    let fty = c.fields[0].ty;
                    vec![(
                        fty,
                        inline_payload_to_value(choice.payload(*bits), types.get(fty).kind),
                    )]
                } else {
                    Vec::new()
                }
            }
            Value::ChoiceRef { tag, payload } => {
                let c = &t.cases[*tag as usize];
                match types.case_shape(ty, *tag) {
                    CaseShape::Ref => vec![(c.fields[0].ty, Value::Ref(payload.clone()))],
                    CaseShape::Boxed => {
                        if let HeapObj::CaseBlock { fields, .. } = payload.obj() {
                            c.fields
                                .iter()
                                .zip(fields)
                                .map(|(f, val)| (f.ty, val.clone()))
                                .collect()
                        } else {
                            Vec::new()
                        }
                    }
                    CaseShape::Empty | CaseShape::Inline => Vec::new(),
                }
            }
            _ => Vec::new(),
        },
        TypeKind::Tuple => {
            if let Value::Ref(r) = v
                && let HeapObj::Tuple { fields, .. } = r.obj()
            {
                t.parameters
                    .iter()
                    .zip(fields)
                    .map(|(&fty, val)| (fty, val.clone()))
                    .collect()
            } else {
                Vec::new()
            }
        }
        TypeKind::Record => {
            if let Value::Ref(r) = v
                && let HeapObj::Record { fields, .. } = r.obj()
            {
                t.fields
                    .iter()
                    .zip(fields)
                    .map(|(f, val)| (f.ty, val.clone()))
                    .collect()
            } else {
                Vec::new()
            }
        }
        TypeKind::List => {
            if let Value::Ref(r) = v
                && let HeapObj::List(items) = r.obj()
            {
                let elem_ty = t.parameters[0];
                items.iter().map(|val| (elem_ty, val.clone())).collect()
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

pub fn value_equal(
    types: &TypeTable,
    hash_key: [u64; 2],
    ty: u32,
    left: &Value,
    right: &Value,
) -> bool {
    compare_values(types, hash_key, ty, left, right, false) == Some(Ordering::Equal)
}

pub fn value_compare(
    types: &TypeTable,
    hash_key: [u64; 2],
    ty: u32,
    left: &Value,
    right: &Value,
) -> Option<Ordering> {
    compare_values(types, hash_key, ty, left, right, true)
}

enum EqTask {
    Compare {
        ty: u32,
        a: Value,
        b: Value,
    },
    TailOrder(Ordering),
    ListRange {
        elem_ty: u32,
        a: HeapRef,
        b: HeapRef,
        idx: usize,
        end: usize,
    },
    MapEntries {
        key_ty: u32,
        val_ty: u32,
        a: HeapRef,
        b: HeapRef,
        next_slot: usize,
    },
    SetEntries {
        elem_ty: u32,
        a: HeapRef,
        b: HeapRef,
        next_slot: usize,
    },
    ProbeKeyMatched,
}

struct ProbeState {
    saved_stack_len: usize,
    key_ty: u32,
    val_ty: Option<u32>,
    needle_k: Value,
    needle_v: Option<Value>,
    target: HeapRef,
    slots: Vec<usize>,
    next_candidate: usize,
    matched_val: Option<Value>,
}

fn target_entry_at(target: &HeapRef, slot: usize, is_map: bool) -> Option<(Value, Option<Value>)> {
    if is_map {
        let HeapObj::Map(mb) = target.obj() else {
            return None;
        };
        let (bk, bv) = mb.entry_at(slot)?;
        Some((bk.clone(), Some(bv.clone())))
    } else {
        let HeapObj::Set(sb) = target.obj() else {
            return None;
        };
        let bk = sb.entry_at(slot)?;
        Some((bk.clone(), None))
    }
}

fn unwind_mismatch(
    ord: Ordering,
    stack: &mut Vec<EqTask>,
    probes: &mut Vec<ProbeState>,
) -> Option<Ordering> {
    while let Some(probe) = probes.last_mut() {
        stack.truncate(probe.saved_stack_len);
        if probe.next_candidate < probe.slots.len() {
            let slot = probe.slots[probe.next_candidate];
            probe.next_candidate += 1;
            let Some((bk, bv)) = target_entry_at(&probe.target, slot, probe.val_ty.is_some())
            else {
                continue;
            };
            probe.matched_val = bv;
            stack.push(EqTask::ProbeKeyMatched);
            stack.push(EqTask::Compare {
                ty: probe.key_ty,
                a: probe.needle_k.clone(),
                b: bk,
            });
            return None;
        }
        probes.pop();
    }
    Some(ord)
}

fn compare_values(
    types: &TypeTable,
    hash_key: [u64; 2],
    ty: u32,
    left: &Value,
    right: &Value,
    order: bool,
) -> Option<Ordering> {
    let required = if order { ABILITY_ORDER } else { ABILITY_EQUAL };
    if (types.abilities(ty) & required) == 0 {
        return None;
    }
    let root_kind = types.get(ty).kind;
    if !is_compound(root_kind) {
        return scalar_compare(root_kind, left, right, order);
    }

    let mut stack: Vec<EqTask> = vec![EqTask::Compare {
        ty,
        a: left.clone(),
        b: right.clone(),
    }];
    let mut probes: Vec<ProbeState> = Vec::new();

    while let Some(task) = stack.pop() {
        match task {
            EqTask::TailOrder(ord) => {
                if ord != Ordering::Equal
                    && let Some(done) = unwind_mismatch(ord, &mut stack, &mut probes)
                {
                    return Some(done);
                }
            }
            EqTask::ProbeKeyMatched => {
                if let Some(probe) = probes.pop()
                    && let (Some(val_ty), Some(va), Some(vb)) =
                        (probe.val_ty, probe.needle_v, probe.matched_val)
                {
                    stack.push(EqTask::Compare {
                        ty: val_ty,
                        a: va,
                        b: vb,
                    });
                }
            }
            EqTask::ListRange {
                elem_ty,
                a,
                b,
                idx,
                end,
            } => {
                let (HeapObj::List(la), HeapObj::List(lb)) = (a.obj(), b.obj()) else {
                    return None;
                };
                let va = la.get(idx)?.clone();
                let vb = lb.get(idx)?.clone();
                if idx + 1 < end {
                    stack.push(EqTask::ListRange {
                        elem_ty,
                        a,
                        b,
                        idx: idx + 1,
                        end,
                    });
                }
                stack.push(EqTask::Compare {
                    ty: elem_ty,
                    a: va,
                    b: vb,
                });
            }
            EqTask::MapEntries {
                key_ty,
                val_ty,
                a,
                b,
                next_slot,
            } => {
                let (HeapObj::Map(ma), HeapObj::Map(mb)) = (a.obj(), b.obj()) else {
                    return None;
                };
                let Some(slot) = ma.next_entry(next_slot) else {
                    continue;
                };
                let Some((k, va)) = ma.entry_at(slot) else {
                    continue;
                };
                let k = k.clone();
                let va = va.clone();
                let Some(hash) = value_hash(types, hash_key, key_ty, &k) else {
                    if let Some(done) = unwind_mismatch(Ordering::Greater, &mut stack, &mut probes)
                    {
                        return Some(done);
                    }
                    continue;
                };
                match mb.slots_for_hash(hash) {
                    HamtHit::Empty => {
                        if let Some(done) =
                            unwind_mismatch(Ordering::Greater, &mut stack, &mut probes)
                        {
                            return Some(done);
                        }
                    }
                    HamtHit::One(bs) => {
                        let Some((bk, bv)) = mb.entry_at(bs) else {
                            if let Some(done) =
                                unwind_mismatch(Ordering::Greater, &mut stack, &mut probes)
                            {
                                return Some(done);
                            }
                            continue;
                        };
                        let bk = bk.clone();
                        let bv = bv.clone();
                        stack.push(EqTask::MapEntries {
                            key_ty,
                            val_ty,
                            a,
                            b,
                            next_slot: slot + 1,
                        });
                        stack.push(EqTask::Compare {
                            ty: val_ty,
                            a: va,
                            b: bv,
                        });
                        stack.push(EqTask::Compare {
                            ty: key_ty,
                            a: k,
                            b: bk,
                        });
                    }
                    HamtHit::Many(slots) => {
                        let slots_vec = slots.to_vec();
                        let Some(&first_slot) = slots_vec.first() else {
                            if let Some(done) =
                                unwind_mismatch(Ordering::Greater, &mut stack, &mut probes)
                            {
                                return Some(done);
                            }
                            continue;
                        };
                        let Some((bk, bv)) = mb.entry_at(first_slot) else {
                            if let Some(done) =
                                unwind_mismatch(Ordering::Greater, &mut stack, &mut probes)
                            {
                                return Some(done);
                            }
                            continue;
                        };
                        let bk = bk.clone();
                        let bv = bv.clone();
                        stack.push(EqTask::MapEntries {
                            key_ty,
                            val_ty,
                            a,
                            b: b.clone(),
                            next_slot: slot + 1,
                        });
                        let saved_stack_len = stack.len();
                        probes.push(ProbeState {
                            saved_stack_len,
                            key_ty,
                            val_ty: Some(val_ty),
                            needle_k: k.clone(),
                            needle_v: Some(va),
                            target: b,
                            slots: slots_vec,
                            next_candidate: 1,
                            matched_val: Some(bv),
                        });
                        stack.push(EqTask::ProbeKeyMatched);
                        stack.push(EqTask::Compare {
                            ty: key_ty,
                            a: k,
                            b: bk,
                        });
                    }
                }
            }
            EqTask::SetEntries {
                elem_ty,
                a,
                b,
                next_slot,
            } => {
                let (HeapObj::Set(sa), HeapObj::Set(sb)) = (a.obj(), b.obj()) else {
                    return None;
                };
                let Some(slot) = sa.next_entry(next_slot) else {
                    continue;
                };
                let Some(elem) = sa.entry_at(slot) else {
                    continue;
                };
                let elem = elem.clone();
                let Some(hash) = value_hash(types, hash_key, elem_ty, &elem) else {
                    if let Some(done) = unwind_mismatch(Ordering::Greater, &mut stack, &mut probes)
                    {
                        return Some(done);
                    }
                    continue;
                };
                match sb.slots_for_hash(hash) {
                    HamtHit::Empty => {
                        if let Some(done) =
                            unwind_mismatch(Ordering::Greater, &mut stack, &mut probes)
                        {
                            return Some(done);
                        }
                    }
                    HamtHit::One(bs) => {
                        let Some(be) = sb.entry_at(bs) else {
                            if let Some(done) =
                                unwind_mismatch(Ordering::Greater, &mut stack, &mut probes)
                            {
                                return Some(done);
                            }
                            continue;
                        };
                        let be = be.clone();
                        stack.push(EqTask::SetEntries {
                            elem_ty,
                            a,
                            b,
                            next_slot: slot + 1,
                        });
                        stack.push(EqTask::Compare {
                            ty: elem_ty,
                            a: elem,
                            b: be,
                        });
                    }
                    HamtHit::Many(slots) => {
                        let slots_vec = slots.to_vec();
                        let Some(&first_slot) = slots_vec.first() else {
                            if let Some(done) =
                                unwind_mismatch(Ordering::Greater, &mut stack, &mut probes)
                            {
                                return Some(done);
                            }
                            continue;
                        };
                        let Some(be) = sb.entry_at(first_slot) else {
                            if let Some(done) =
                                unwind_mismatch(Ordering::Greater, &mut stack, &mut probes)
                            {
                                return Some(done);
                            }
                            continue;
                        };
                        let be = be.clone();
                        stack.push(EqTask::SetEntries {
                            elem_ty,
                            a,
                            b: b.clone(),
                            next_slot: slot + 1,
                        });
                        let saved_stack_len = stack.len();
                        probes.push(ProbeState {
                            saved_stack_len,
                            key_ty: elem_ty,
                            val_ty: None,
                            needle_k: elem.clone(),
                            needle_v: None,
                            target: b,
                            slots: slots_vec,
                            next_candidate: 1,
                            matched_val: None,
                        });
                        stack.push(EqTask::ProbeKeyMatched);
                        stack.push(EqTask::Compare {
                            ty: elem_ty,
                            a: elem,
                            b: be,
                        });
                    }
                }
            }
            EqTask::Compare { ty: cur_ty, a, b } => {
                let kind = types.get(cur_ty).kind;
                if !is_compound(kind) {
                    let ord = scalar_compare(kind, &a, &b, order)?;
                    if ord != Ordering::Equal
                        && let Some(done) = unwind_mismatch(ord, &mut stack, &mut probes)
                    {
                        return Some(done);
                    }
                    continue;
                }
                match kind {
                    TypeKind::Choice => {
                        let ta = a.as_tag();
                        let tb = b.as_tag();
                        if ta != tb {
                            if let Some(done) =
                                unwind_mismatch(ta.cmp(&tb), &mut stack, &mut probes)
                            {
                                return Some(done);
                            }
                            continue;
                        }
                        let ca = extract_seq_children(types, cur_ty, &a);
                        let cb = extract_seq_children(types, cur_ty, &b);
                        for ((fty, va), (_, vb)) in ca.into_iter().zip(cb).rev() {
                            stack.push(EqTask::Compare {
                                ty: fty,
                                a: va,
                                b: vb,
                            });
                        }
                    }
                    TypeKind::List => {
                        let (Value::Ref(ra), Value::Ref(rb)) = (&a, &b) else {
                            return None;
                        };
                        let (HeapObj::List(la), HeapObj::List(lb)) = (ra.obj(), rb.obj()) else {
                            return None;
                        };
                        let len_cmp = la.len().cmp(&lb.len());
                        if !order && len_cmp != Ordering::Equal {
                            if let Some(done) =
                                unwind_mismatch(Ordering::Greater, &mut stack, &mut probes)
                            {
                                return Some(done);
                            }
                            continue;
                        }
                        let min_len = la.len().min(lb.len());
                        if order && len_cmp != Ordering::Equal {
                            stack.push(EqTask::TailOrder(len_cmp));
                        }
                        if min_len > 0 {
                            let elem_ty = types.get(cur_ty).parameters[0];
                            stack.push(EqTask::ListRange {
                                elem_ty,
                                a: ra.clone(),
                                b: rb.clone(),
                                idx: 0,
                                end: min_len,
                            });
                        }
                    }
                    TypeKind::Tuple | TypeKind::Record => {
                        let ca = extract_seq_children(types, cur_ty, &a);
                        let cb = extract_seq_children(types, cur_ty, &b);
                        let len_cmp = ca.len().cmp(&cb.len());
                        if !order && len_cmp != Ordering::Equal {
                            if let Some(done) =
                                unwind_mismatch(Ordering::Greater, &mut stack, &mut probes)
                            {
                                return Some(done);
                            }
                            continue;
                        }
                        let min_len = ca.len().min(cb.len());
                        if order && len_cmp != Ordering::Equal {
                            stack.push(EqTask::TailOrder(len_cmp));
                        }
                        for i in (0..min_len).rev() {
                            stack.push(EqTask::Compare {
                                ty: ca[i].0,
                                a: ca[i].1.clone(),
                                b: cb[i].1.clone(),
                            });
                        }
                    }
                    TypeKind::Map => {
                        if order {
                            return None;
                        }
                        let (Value::Ref(ra), Value::Ref(rb)) = (&a, &b) else {
                            return None;
                        };
                        let (HeapObj::Map(ma), HeapObj::Map(mb)) = (ra.obj(), rb.obj()) else {
                            return None;
                        };
                        if ma.len() != mb.len() {
                            if let Some(done) =
                                unwind_mismatch(Ordering::Greater, &mut stack, &mut probes)
                            {
                                return Some(done);
                            }
                            continue;
                        }
                        if ma.is_empty() {
                            continue;
                        }
                        let tdef = types.get(cur_ty);
                        stack.push(EqTask::MapEntries {
                            key_ty: tdef.parameters[0],
                            val_ty: tdef.parameters[1],
                            a: ra.clone(),
                            b: rb.clone(),
                            next_slot: 0,
                        });
                    }
                    TypeKind::Set => {
                        if order {
                            return None;
                        }
                        let (Value::Ref(ra), Value::Ref(rb)) = (&a, &b) else {
                            return None;
                        };
                        let (HeapObj::Set(sa), HeapObj::Set(sb)) = (ra.obj(), rb.obj()) else {
                            return None;
                        };
                        if sa.len() != sb.len() {
                            if let Some(done) =
                                unwind_mismatch(Ordering::Greater, &mut stack, &mut probes)
                            {
                                return Some(done);
                            }
                            continue;
                        }
                        if sa.is_empty() {
                            continue;
                        }
                        let elem_ty = types.get(cur_ty).parameters[0];
                        stack.push(EqTask::SetEntries {
                            elem_ty,
                            a: ra.clone(),
                            b: rb.clone(),
                            next_slot: 0,
                        });
                    }
                    _ => return None,
                }
            }
        }
    }

    Some(Ordering::Equal)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::rc::Rc;

    use mo_bytecode::types::TypeTable;
    use mo_bytecode::{
        BigIntSign, Capability, LayoutDef, LayoutKind, NO_INDEX, TypeCase, TypeDef, TypeField,
        TypeKind,
    };

    use super::*;
    use crate::Heap;
    use crate::table::{MoMap, MoSet};

    fn base_ty(kind: TypeKind) -> TypeDef {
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
    fn equality_and_total_ordering_cover_every_scalar_and_compound_kind() {
        let mut defs = Vec::new();
        let mut layouts = Vec::new();
        let mut add = |t: TypeDef| -> u32 {
            let i = defs.len() as u32;
            defs.push(t);
            i
        };
        let unit = add(base_ty(TypeKind::Unit));
        let bool_ty = add(base_ty(TypeKind::Bool));
        let byte_ty = add(base_ty(TypeKind::Byte));
        let int_ty = add(base_ty(TypeKind::Int));
        let float_ty = add(base_ty(TypeKind::Float));
        let char_ty = add(base_ty(TypeKind::Char));
        let time_ty = add(base_ty(TypeKind::Time));
        let dur_ty = add(base_ty(TypeKind::Duration));
        let dec_ty = add(base_ty(TypeKind::Decimal));
        let range_ty = add(base_ty(TypeKind::Range));
        let text_ty = add(base_ty(TypeKind::Text));
        let bytes_ty = add(base_ty(TypeKind::Bytes));
        let bigint_ty = add(base_ty(TypeKind::BigInt));
        let mut cap_def = base_ty(TypeKind::Capability);
        cap_def.capability = Some(Capability::ProcessId);
        let cap_ty = add(cap_def);

        let mut tup_def = base_ty(TypeKind::Tuple);
        tup_def.parameters = vec![int_ty, text_ty];
        let tup_ty = add(tup_def);
        layouts.push(LayoutDef {
            kind: LayoutKind::Tuple,
            ty: tup_ty,
            case_index: NO_INDEX,
            function: NO_INDEX,
            fields: vec![int_ty, text_ty],
        });

        let mut rec_def = base_ty(TypeKind::Record);
        rec_def.name = Some("R".to_string());
        rec_def.has_fields = true;
        rec_def.fields = vec![
            TypeField {
                name_idx: None,
                name: Some("a".to_string()),
                ty: int_ty,
            },
            TypeField {
                name_idx: None,
                name: Some("b".to_string()),
                ty: text_ty,
            },
        ];
        let rec_ty = add(rec_def);
        layouts.push(LayoutDef {
            kind: LayoutKind::Record,
            ty: rec_ty,
            case_index: NO_INDEX,
            function: NO_INDEX,
            fields: vec![int_ty, text_ty],
        });

        let mut ch_def = base_ty(TypeKind::Choice);
        ch_def.name = Some("C".to_string());
        ch_def.cases = vec![
            TypeCase {
                name_idx: 0,
                name: "E".to_string(),
                fields: Vec::new(),
                unnamed: false,
            },
            TypeCase {
                name_idx: 0,
                name: "I".to_string(),
                fields: vec![TypeField {
                    name_idx: None,
                    name: None,
                    ty: int_ty,
                }],
                unnamed: true,
            },
            TypeCase {
                name_idx: 0,
                name: "T".to_string(),
                fields: vec![TypeField {
                    name_idx: None,
                    name: None,
                    ty: text_ty,
                }],
                unnamed: true,
            },
            TypeCase {
                name_idx: 0,
                name: "B".to_string(),
                fields: vec![
                    TypeField {
                        name_idx: None,
                        name: Some("x".to_string()),
                        ty: int_ty,
                    },
                    TypeField {
                        name_idx: None,
                        name: Some("y".to_string()),
                        ty: text_ty,
                    },
                ],
                unnamed: false,
            },
        ];
        let ch_ty = add(ch_def);
        layouts.push(LayoutDef {
            kind: LayoutKind::Case,
            ty: ch_ty,
            case_index: 3,
            function: NO_INDEX,
            fields: vec![int_ty, text_ty],
        });

        let mut list_def = base_ty(TypeKind::List);
        list_def.parameters = vec![int_ty];
        let list_ty = add(list_def);
        let mut set_def = base_ty(TypeKind::Set);
        set_def.parameters = vec![int_ty];
        let set_ty = add(set_def);
        let mut map_def = base_ty(TypeKind::Map);
        map_def.parameters = vec![text_ty, int_ty];
        let map_ty = add(map_def);

        let types = TypeTable::finish(defs, layouts).expect("types");
        let heap = Heap::new(4 * 1024 * 1024);
        let key = heap.hash_key();
        let eq = |ty, a: &Value, b: &Value| value_equal(&types, key, ty, a, b);
        let cmp = |ty, a: &Value, b: &Value| value_compare(&types, key, ty, a, b);

        assert!(eq(unit, &Value::Unit, &Value::Unit));
        assert_eq!(
            cmp(bool_ty, &Value::Bool(false), &Value::Bool(true)),
            Some(Ordering::Less)
        );
        assert_eq!(
            cmp(byte_ty, &Value::Byte(2), &Value::Byte(1)),
            Some(Ordering::Greater)
        );
        assert_eq!(
            cmp(char_ty, &Value::Char('a'), &Value::Char('b')),
            Some(Ordering::Less)
        );
        assert_eq!(
            cmp(time_ty, &Value::Time(1), &Value::Time(2)),
            Some(Ordering::Less)
        );
        assert_eq!(
            cmp(dur_ty, &Value::Duration(5), &Value::Duration(5)),
            Some(Ordering::Equal)
        );

        let d1 = heap.decimal(10).expect("d1");
        let d2 = heap.decimal(20).expect("d2");
        assert_eq!(cmp(dec_ty, &d1, &d2), Some(Ordering::Less));

        assert!(!eq(
            float_ty,
            &Value::Float(f64::NAN),
            &Value::Float(f64::NAN)
        ));
        assert_eq!(
            cmp(float_ty, &Value::Float(f64::NAN), &Value::Float(f64::NAN)),
            Some(Ordering::Equal)
        );
        assert_eq!(
            cmp(float_ty, &Value::Float(1.0), &Value::Float(f64::NAN)),
            Some(Ordering::Less)
        );
        assert_eq!(
            cmp(float_ty, &Value::Float(f64::NAN), &Value::Float(1.0)),
            Some(Ordering::Greater)
        );
        assert_eq!(
            cmp(float_ty, &Value::Float(-0.0), &Value::Float(0.0)),
            Some(Ordering::Equal)
        );

        let r1 = heap.range(1, 5).expect("r1");
        let r2 = heap.range(1, 6).expect("r2");
        assert!(eq(range_ty, &r1, &r1));
        assert!(!eq(range_ty, &r1, &r2));
        assert_eq!(cmp(range_ty, &r1, &r2), None);

        let ta = heap.alloc_text("a".into()).expect("ta");
        let tb = heap.alloc_text("b".into()).expect("tb");
        assert_eq!(cmp(text_ty, &ta, &tb), Some(Ordering::Less));
        assert!(eq(text_ty, &ta, &ta));

        let ba = heap.alloc_bytes(vec![1, 2]).expect("ba");
        let bb = heap.alloc_bytes(vec![1, 3]).expect("bb");
        assert_eq!(cmp(bytes_ty, &ba, &bb), Some(Ordering::Less));

        let bn = heap
            .alloc_bigint(BigIntSign::Negative, vec![5])
            .expect("bn");
        let bz = heap.alloc_bigint(BigIntSign::Zero, Vec::new()).expect("bz");
        let bp1 = heap
            .alloc_bigint(BigIntSign::Positive, vec![5])
            .expect("bp1");
        let bp2 = heap
            .alloc_bigint(BigIntSign::Positive, vec![1, 1])
            .expect("bp2");
        let bn2 = heap
            .alloc_bigint(BigIntSign::Negative, vec![1, 1])
            .expect("bn2");
        assert_eq!(cmp(bigint_ty, &bn2, &bn), Some(Ordering::Less));
        assert_eq!(cmp(bigint_ty, &bn, &bz), Some(Ordering::Less));
        assert_eq!(cmp(bigint_ty, &bz, &bp1), Some(Ordering::Less));
        assert_eq!(cmp(bigint_ty, &bp1, &bp2), Some(Ordering::Less));

        let p1 = heap
            .alloc_capability(Capability::ProcessId, cap_ty, Rc::new(1u64))
            .expect("p1");
        let p2 = heap
            .alloc_capability(Capability::ProcessId, cap_ty, Rc::new(2u64))
            .expect("p2");
        assert!(eq(cap_ty, &p1, &p1));
        assert!(!eq(cap_ty, &p1, &p2));
        assert_eq!(cmp(cap_ty, &p1, &p2), None);

        let t1 = heap
            .construct(&types, 0, vec![Value::Int(1), ta.clone()])
            .expect("t1");
        let t2 = heap
            .construct(&types, 0, vec![Value::Int(1), tb.clone()])
            .expect("t2");
        assert_eq!(cmp(tup_ty, &t1, &t2), Some(Ordering::Less));

        let rec1 = heap
            .construct(&types, 1, vec![Value::Int(1), ta.clone()])
            .expect("rec1");
        let rec2 = heap
            .construct(&types, 1, vec![Value::Int(2), ta.clone()])
            .expect("rec2");
        assert_eq!(cmp(rec_ty, &rec1, &rec2), Some(Ordering::Less));

        let ce = heap.make_case(&types, ch_ty, 0, Vec::new()).expect("ce");
        let ci1 = heap
            .make_case(&types, ch_ty, 1, vec![Value::Int(1)])
            .expect("ci1");
        let ci2 = heap
            .make_case(&types, ch_ty, 1, vec![Value::Int(2)])
            .expect("ci2");
        let ct1 = heap
            .make_case(&types, ch_ty, 2, vec![ta.clone()])
            .expect("ct1");
        let ct2 = heap
            .make_case(&types, ch_ty, 2, vec![tb.clone()])
            .expect("ct2");
        let cb1 = heap
            .make_case(&types, ch_ty, 3, vec![Value::Int(1), ta.clone()])
            .expect("cb1");
        let cb2 = heap
            .make_case(&types, ch_ty, 3, vec![Value::Int(1), tb.clone()])
            .expect("cb2");
        assert_eq!(cmp(ch_ty, &ce, &ci1), Some(Ordering::Less));
        assert_eq!(cmp(ch_ty, &ci1, &ci2), Some(Ordering::Less));
        assert_eq!(cmp(ch_ty, &ct1, &ct2), Some(Ordering::Less));
        assert_eq!(cmp(ch_ty, &cb1, &cb2), Some(Ordering::Less));
        assert!(eq(ch_ty, &cb1, &cb1));

        let l1 = heap
            .alloc_list(VecDeque::from([Value::Int(1), Value::Int(2)]))
            .expect("l1");
        let l2 = heap
            .alloc_list(VecDeque::from([Value::Int(1), Value::Int(3)]))
            .expect("l2");
        let l3 = heap
            .alloc_list(VecDeque::from([Value::Int(1)]))
            .expect("l3");
        assert_eq!(cmp(list_ty, &l1, &l2), Some(Ordering::Less));
        assert_eq!(cmp(list_ty, &l3, &l1), Some(Ordering::Less));

        let mut s1 = MoSet::new(int_ty);
        s1.add(&types, &heap, Value::Int(1)).expect("s1");
        s1.add(&types, &heap, Value::Int(2)).expect("s1");
        let mut s2 = MoSet::new(int_ty);
        s2.add(&types, &heap, Value::Int(2)).expect("s2");
        s2.add(&types, &heap, Value::Int(1)).expect("s2");
        let mut s3 = MoSet::new(int_ty);
        s3.add(&types, &heap, Value::Int(1)).expect("s3");
        let sv1 = heap.alloc_set(s1).expect("sv1");
        let sv2 = heap.alloc_set(s2).expect("sv2");
        let sv3 = heap.alloc_set(s3).expect("sv3");
        assert!(eq(set_ty, &sv1, &sv2));
        assert!(!eq(set_ty, &sv1, &sv3));

        let mut m1 = MoMap::new(text_ty, int_ty);
        m1.set(&types, &heap, ta.clone(), Value::Int(1))
            .expect("m1");
        m1.set(&types, &heap, tb.clone(), Value::Int(2))
            .expect("m1");
        let mut m2 = MoMap::new(text_ty, int_ty);
        m2.set(&types, &heap, tb.clone(), Value::Int(2))
            .expect("m2");
        m2.set(&types, &heap, ta.clone(), Value::Int(1))
            .expect("m2");
        let mut m3 = MoMap::new(text_ty, int_ty);
        m3.set(&types, &heap, ta, Value::Int(9)).expect("m3");
        m3.set(&types, &heap, tb, Value::Int(2)).expect("m3");
        let mv1 = heap.alloc_map(m1).expect("mv1");
        let mv2 = heap.alloc_map(m2).expect("mv2");
        let mv3 = heap.alloc_map(m3).expect("mv3");
        assert!(eq(map_ty, &mv1, &mv2));
        assert!(!eq(map_ty, &mv1, &mv3));
    }
}
