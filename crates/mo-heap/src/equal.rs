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
