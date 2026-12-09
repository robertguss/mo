use std::collections::VecDeque;

use mo_bytecode::types::TypeTable;
use mo_bytecode::{CaseShape, ServiceDef, TypeKind};
use mo_def::limits::MO_LIMIT_MCP_VALUE_DEPTH;
use mo_heap::table::{MoMap, MoSet};
use mo_heap::{Heap, HeapObj, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueBridgeStatus {
    Ok,
    Invalid,
    Memory,
    Limit,
}

pub struct ValueBridge<'a> {
    pub protocol: &'a TypeTable,
    pub service: &'a TypeTable,
    pub descriptor: &'a ServiceDef,
    pub value_ty: u32,
    pub work: Option<&'a mut u64>,
    pub node_limit: usize,
}

const SCALAR_KINDS: &[TypeKind] = &[
    TypeKind::Unit,
    TypeKind::Bool,
    TypeKind::Byte,
    TypeKind::Int,
    TypeKind::Float,
    TypeKind::Char,
    TypeKind::Time,
    TypeKind::Duration,
    TypeKind::Decimal,
    TypeKind::Text,
    TypeKind::Bytes,
    TypeKind::BigInt,
    TypeKind::Range,
];

fn scalar_tag(kind: TypeKind) -> Option<u32> {
    SCALAR_KINDS
        .iter()
        .position(|&k| k == kind)
        .map(|i| i as u32)
}

fn is_composite(kind: TypeKind) -> bool {
    matches!(
        kind,
        TypeKind::Tuple
            | TypeKind::List
            | TypeKind::Set
            | TypeKind::Map
            | TypeKind::Record
            | TypeKind::Choice
    )
}

fn case_field(types: &TypeTable, ty: u32, val: &Value, field: usize) -> Option<Value> {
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

impl ValueBridge<'_> {
    fn charge(&mut self, amount: u64) -> bool {
        let Some(ref mut w) = self.work else {
            return true;
        };
        if amount > **w {
            **w = 0;
            return false;
        }
        **w -= amount;
        true
    }

    fn scalar_ty(&self) -> u32 {
        self.protocol.get(self.value_ty).cases[0].fields[0].ty
    }

    fn is_struct(&self, svc_ty: u32) -> bool {
        self.descriptor
            .shapes
            .binary_search_by_key(&svc_ty, |s| s.ty)
            .ok()
            .is_some_and(|i| self.descriptor.shapes[i].is_struct)
    }

    fn charge_scalar(&mut self, kind: TypeKind, val: &Value, packed: bool) -> bool {
        if self.work.is_none() {
            return true;
        }
        if !self.charge(1) {
            return false;
        }
        let (eff_kind, eff_val) = if packed {
            let sty = self.scalar_ty();
            let tag = val.as_tag();
            let shape = &self.protocol.get(sty).cases[tag as usize];
            if shape.fields.is_empty() {
                return true;
            }
            let fk = self.protocol.get(shape.fields[0].ty).kind;
            let Some(inner) = case_field(self.protocol, sty, val, 0) else {
                return false;
            };
            (fk, inner)
        } else {
            (kind, val.clone())
        };
        let extra = match eff_kind {
            TypeKind::Text => eff_val.as_text().len() as u64,
            TypeKind::Bytes => eff_val.as_bytes().len() as u64,
            TypeKind::BigInt => eff_val.as_bigint().1.len() as u64,
            TypeKind::List if packed => eff_val.as_list().len() as u64,
            _ => 0,
        };
        self.charge(extra)
    }

    pub fn pack(
        &mut self,
        to: &Heap,
        svc_ty: u32,
        val: &Value,
        byte_limit: usize,
    ) -> Result<Value, ValueBridgeStatus> {
        let mut nodes = if self.node_limit == 0 {
            usize::MAX
        } else {
            self.node_limit
        };
        self.pack_inner(
            to,
            svc_ty,
            val,
            byte_limit,
            MO_LIMIT_MCP_VALUE_DEPTH as u32,
            &mut nodes,
        )
    }

    fn pack_inner(
        &mut self,
        to: &Heap,
        svc_ty: u32,
        val: &Value,
        byte_limit: usize,
        depth: u32,
        nodes: &mut usize,
    ) -> Result<Value, ValueBridgeStatus> {
        if depth == 0 || *nodes == 0 || !self.charge(1) {
            return Err(ValueBridgeStatus::Limit);
        }
        *nodes -= 1;

        let t = self.service.get(svc_ty);
        if !is_composite(t.kind) {
            if !self.charge_scalar(t.kind, val, false) {
                return Err(ValueBridgeStatus::Limit);
            }
            let sty = self.scalar_ty();
            let leaf = pack_scalar(self.protocol, sty, to, t.kind, val, byte_limit)?;
            return to
                .make_case(self.protocol, self.value_ty, 0, vec![leaf])
                .map_err(|_| ValueBridgeStatus::Memory);
        }

        let mut variant = false;
        let mut tag = 0u32;
        let children: Vec<(u32, Value)> = match t.kind {
            TypeKind::Choice => {
                tag = val.as_tag();
                variant = !self.is_struct(svc_ty);
                let case = &t.cases[tag as usize];
                let mut v = Vec::with_capacity(case.fields.len());
                for (i, f) in case.fields.iter().enumerate() {
                    let c = case_field(self.service, svc_ty, val, i)
                        .ok_or(ValueBridgeStatus::Invalid)?;
                    v.push((f.ty, c));
                }
                v
            }
            TypeKind::Record => {
                let HeapObj::Record { fields, .. } = val.as_heap_ref().obj() else {
                    return Err(ValueBridgeStatus::Invalid);
                };
                fields
                    .iter()
                    .zip(&t.fields)
                    .map(|(v, f)| (f.ty, v.clone()))
                    .collect()
            }
            TypeKind::Tuple => {
                let HeapObj::Tuple { fields, .. } = val.as_heap_ref().obj() else {
                    return Err(ValueBridgeStatus::Invalid);
                };
                fields
                    .iter()
                    .zip(&t.parameters)
                    .map(|(v, &ty)| (ty, v.clone()))
                    .collect()
            }
            TypeKind::List => {
                let ety = t.parameters[0];
                val.as_list().iter().map(|v| (ety, v.clone())).collect()
            }
            TypeKind::Set => {
                let ety = t.parameters[0];
                val.as_set().iter().map(|v| (ety, v.clone())).collect()
            }
            TypeKind::Map => {
                let kty = t.parameters[0];
                let vty = t.parameters[1];
                let m = val.as_map();
                if m.len() > (u32::MAX / 2) as usize {
                    return Err(ValueBridgeStatus::Limit);
                }
                let mut v = Vec::with_capacity(m.len() * 2);
                for (k, val_item) in m.iter() {
                    v.push((kty, k.clone()));
                    v.push((vty, val_item.clone()));
                }
                v
            }
            _ => return Err(ValueBridgeStatus::Invalid),
        };

        if children.len() > *nodes || !self.charge(children.len() as u64) {
            return Err(ValueBridgeStatus::Limit);
        }

        let mut list = VecDeque::with_capacity(children.len());
        for (cty, cval) in children {
            list.push_back(self.pack_inner(to, cty, &cval, byte_limit, depth - 1, nodes)?);
        }
        let list_val = to.alloc_list(list).map_err(|_| ValueBridgeStatus::Memory)?;
        if variant {
            to.make_case(
                self.protocol,
                self.value_ty,
                2,
                vec![Value::Int(i64::from(tag)), list_val],
            )
            .map_err(|_| ValueBridgeStatus::Memory)
        } else {
            to.make_case(self.protocol, self.value_ty, 1, vec![list_val])
                .map_err(|_| ValueBridgeStatus::Memory)
        }
    }

    pub fn unpack(
        &mut self,
        to: &Heap,
        svc_ty: u32,
        val: &Value,
        byte_limit: usize,
    ) -> Result<Value, ValueBridgeStatus> {
        self.unpack_inner(to, svc_ty, val, byte_limit, MO_LIMIT_MCP_VALUE_DEPTH as u32)
    }

    fn unpack_inner(
        &mut self,
        to: &Heap,
        svc_ty: u32,
        val: &Value,
        byte_limit: usize,
        depth: u32,
    ) -> Result<Value, ValueBridgeStatus> {
        if depth == 0 || !self.charge(1) {
            return Err(ValueBridgeStatus::Limit);
        }
        let t = self.service.get(svc_ty);
        let shape = val.as_tag();
        if !is_composite(t.kind) {
            if shape != 0 {
                return Err(ValueBridgeStatus::Invalid);
            }
            let scalar = case_field(self.protocol, self.value_ty, val, 0)
                .ok_or(ValueBridgeStatus::Invalid)?;
            if !self.charge_scalar(t.kind, &scalar, true) {
                return Err(ValueBridgeStatus::Limit);
            }
            let sty = self.scalar_ty();
            return unpack_scalar(self.protocol, sty, to, t.kind, &scalar, byte_limit);
        }

        let (tag, list_val) = if t.kind == TypeKind::Choice && !self.is_struct(svc_ty) {
            if shape != 2 {
                return Err(ValueBridgeStatus::Invalid);
            }
            let choice = case_field(self.protocol, self.value_ty, val, 0)
                .ok_or(ValueBridgeStatus::Invalid)?
                .as_int();
            if choice < 0 || (choice as usize) >= t.cases.len() {
                return Err(ValueBridgeStatus::Invalid);
            }
            let list = case_field(self.protocol, self.value_ty, val, 1)
                .ok_or(ValueBridgeStatus::Invalid)?;
            (choice as u32, list)
        } else {
            if shape != 1 {
                return Err(ValueBridgeStatus::Invalid);
            }
            let list = case_field(self.protocol, self.value_ty, val, 0)
                .ok_or(ValueBridgeStatus::Invalid)?;
            (0u32, list)
        };

        let items = list_val.as_list();
        let count = items.len();
        match t.kind {
            TypeKind::Choice if count != t.cases[tag as usize].fields.len() => {
                return Err(ValueBridgeStatus::Invalid);
            }
            TypeKind::Record if count != t.fields.len() => {
                return Err(ValueBridgeStatus::Invalid);
            }
            TypeKind::Tuple if count != t.parameters.len() => {
                return Err(ValueBridgeStatus::Invalid);
            }
            TypeKind::Map if !count.is_multiple_of(2) => {
                return Err(ValueBridgeStatus::Invalid);
            }
            _ => {}
        }
        if !self.charge(count as u64) {
            return Err(ValueBridgeStatus::Limit);
        }

        let mut built = Vec::with_capacity(count);
        for (i, item) in items.iter().enumerate() {
            let child_ty = match t.kind {
                TypeKind::Choice => t.cases[tag as usize].fields[i].ty,
                TypeKind::Record => t.fields[i].ty,
                TypeKind::Tuple => t.parameters[i],
                TypeKind::Map => t.parameters[i % 2],
                _ => t.parameters[0],
            };
            built.push(self.unpack_inner(to, child_ty, item, byte_limit, depth - 1)?);
        }

        match t.kind {
            TypeKind::List => to
                .alloc_list(VecDeque::from(built))
                .map_err(|_| ValueBridgeStatus::Memory),
            TypeKind::Choice => to
                .make_case(self.service, svc_ty, tag, built)
                .map_err(|_| ValueBridgeStatus::Memory),
            TypeKind::Record => {
                let layout = self
                    .service
                    .find_record_layout(svc_ty)
                    .ok_or(ValueBridgeStatus::Invalid)?;
                to.construct(self.service, layout, built)
                    .map_err(|_| ValueBridgeStatus::Memory)
            }
            TypeKind::Tuple => {
                let layout = self
                    .service
                    .find_tuple_layout(svc_ty)
                    .ok_or(ValueBridgeStatus::Invalid)?;
                to.construct(self.service, layout, built)
                    .map_err(|_| ValueBridgeStatus::Memory)
            }
            TypeKind::Set => {
                let mut set = MoSet::new(t.parameters[0]);
                for item in built {
                    set.add(self.service, to, item)
                        .map_err(|_| ValueBridgeStatus::Memory)?;
                }
                if set.len() != count {
                    return Err(ValueBridgeStatus::Invalid);
                }
                to.alloc_set(set).map_err(|_| ValueBridgeStatus::Memory)
            }
            TypeKind::Map => {
                let mut map = MoMap::new(t.parameters[0], t.parameters[1]);
                let mut iter = built.into_iter();
                while let (Some(k), Some(v)) = (iter.next(), iter.next()) {
                    map.set(self.service, to, k, v)
                        .map_err(|_| ValueBridgeStatus::Memory)?;
                }
                if map.len() != count / 2 {
                    return Err(ValueBridgeStatus::Invalid);
                }
                to.alloc_map(map).map_err(|_| ValueBridgeStatus::Memory)
            }
            _ => Err(ValueBridgeStatus::Invalid),
        }
    }
}

fn copy_leaf(
    to: &Heap,
    kind: TypeKind,
    val: &Value,
    byte_limit: usize,
) -> Result<Value, ValueBridgeStatus> {
    match kind {
        TypeKind::Unit => Ok(Value::Unit),
        TypeKind::Bool => Ok(Value::Bool(val.as_bool())),
        TypeKind::Byte => Ok(Value::Byte(val.as_byte())),
        TypeKind::Int => Ok(Value::Int(val.as_int())),
        TypeKind::Float => Ok(Value::Float(val.as_float())),
        TypeKind::Char => Ok(Value::Char(val.as_char())),
        TypeKind::Time => Ok(Value::Time(val.as_time())),
        TypeKind::Decimal => to
            .decimal(val.as_decimal())
            .map_err(|_| ValueBridgeStatus::Memory),
        TypeKind::Text => {
            let s = val.as_text();
            if s.len() > byte_limit {
                return Err(ValueBridgeStatus::Limit);
            }
            to.alloc_text(s.to_string())
                .map_err(|_| ValueBridgeStatus::Memory)
        }
        TypeKind::BigInt => {
            let (sign, mag) = val.as_bigint();
            if mag.len() > byte_limit {
                return Err(ValueBridgeStatus::Limit);
            }
            to.alloc_bigint(sign, mag.to_vec())
                .map_err(|_| ValueBridgeStatus::Memory)
        }
        _ => Err(ValueBridgeStatus::Invalid),
    }
}

fn pack_scalar(
    protocol: &TypeTable,
    scalar_ty: u32,
    to: &Heap,
    kind: TypeKind,
    val: &Value,
    byte_limit: usize,
) -> Result<Value, ValueBridgeStatus> {
    let tag = scalar_tag(kind).ok_or(ValueBridgeStatus::Invalid)?;
    let fields = match kind {
        TypeKind::Unit => Vec::new(),
        TypeKind::Range => {
            let (s, e) = val.as_range();
            vec![Value::Int(s), Value::Int(e)]
        }
        TypeKind::Duration => vec![Value::Int(val.as_duration())],
        TypeKind::Bytes => {
            let b = val.as_bytes();
            if b.len() > byte_limit {
                return Err(ValueBridgeStatus::Limit);
            }
            let list: VecDeque<Value> = b.iter().copied().map(Value::Byte).collect();
            let list_val = to.alloc_list(list).map_err(|_| ValueBridgeStatus::Memory)?;
            vec![list_val]
        }
        _ => vec![copy_leaf(to, kind, val, byte_limit)?],
    };
    to.make_case(protocol, scalar_ty, tag, fields)
        .map_err(|_| ValueBridgeStatus::Memory)
}

fn unpack_scalar(
    protocol: &TypeTable,
    scalar_ty: u32,
    to: &Heap,
    kind: TypeKind,
    val: &Value,
    byte_limit: usize,
) -> Result<Value, ValueBridgeStatus> {
    let tag = scalar_tag(kind).ok_or(ValueBridgeStatus::Invalid)?;
    if val.as_tag() != tag {
        return Err(ValueBridgeStatus::Invalid);
    }
    match kind {
        TypeKind::Unit => Ok(Value::Unit),
        TypeKind::Range => {
            let s = case_field(protocol, scalar_ty, val, 0)
                .ok_or(ValueBridgeStatus::Invalid)?
                .as_int();
            let e = case_field(protocol, scalar_ty, val, 1)
                .ok_or(ValueBridgeStatus::Invalid)?
                .as_int();
            to.range(s, e).map_err(|_| ValueBridgeStatus::Memory)
        }
        TypeKind::Duration => {
            let d = case_field(protocol, scalar_ty, val, 0)
                .ok_or(ValueBridgeStatus::Invalid)?
                .as_int();
            Ok(Value::Duration(d))
        }
        TypeKind::Bytes => {
            let list_val =
                case_field(protocol, scalar_ty, val, 0).ok_or(ValueBridgeStatus::Invalid)?;
            let list = list_val.as_list();
            if list.len() > byte_limit {
                return Err(ValueBridgeStatus::Limit);
            }
            let bytes: Vec<u8> = list.iter().map(Value::as_byte).collect();
            to.alloc_bytes(bytes).map_err(|_| ValueBridgeStatus::Memory)
        }
        _ => {
            let inner =
                case_field(protocol, scalar_ty, val, 0).ok_or(ValueBridgeStatus::Invalid)?;
            copy_leaf(to, kind, &inner, byte_limit)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mo_bytecode::{
        BigIntSign, LayoutDef, LayoutKind, ServiceShape, TypeCase, TypeDef, TypeField,
    };
    use mo_heap::equal::value_equal;

    fn prim_td(kind: TypeKind) -> TypeDef {
        let is_reference = matches!(
            kind,
            TypeKind::Text
                | TypeKind::Bytes
                | TypeKind::BigInt
                | TypeKind::Decimal
                | TypeKind::Range
        );
        TypeDef {
            kind,
            parameters: Vec::new(),
            result: 0,
            function: 0,
            capability: None,
            name_idx: None,
            name: None,
            fields: Vec::new(),
            cases: Vec::new(),
            is_reference,
            has_fields: false,
        }
    }

    fn field(ty: u32) -> TypeField {
        TypeField {
            name_idx: None,
            name: None,
            ty,
        }
    }

    fn tcase(name: &str, fields: Vec<TypeField>) -> TypeCase {
        TypeCase {
            name_idx: 0,
            name: name.to_string(),
            fields,
            unnamed: false,
        }
    }

    fn build_protocol_types() -> (TypeTable, u32) {
        let mut items: Vec<TypeDef> = SCALAR_KINDS.iter().map(|&k| prim_td(k)).collect();
        let byte_list_ty = items.len() as u32;
        items.push(TypeDef {
            kind: TypeKind::List,
            parameters: vec![2],
            result: 0,
            function: 0,
            capability: None,
            name_idx: None,
            name: None,
            fields: Vec::new(),
            cases: Vec::new(),
            is_reference: true,
            has_fields: false,
        });
        let scalar_ty = items.len() as u32;
        items.push(TypeDef {
            kind: TypeKind::Choice,
            parameters: Vec::new(),
            result: 0,
            function: 0,
            capability: None,
            name_idx: None,
            name: Some("Scalar".to_string()),
            fields: Vec::new(),
            cases: vec![
                tcase("Unit", vec![]),
                tcase("Bool", vec![field(1)]),
                tcase("Byte", vec![field(2)]),
                tcase("Int", vec![field(3)]),
                tcase("Float", vec![field(4)]),
                tcase("Char", vec![field(5)]),
                tcase("Time", vec![field(6)]),
                tcase("Duration", vec![field(3)]),
                tcase("Decimal", vec![field(8)]),
                tcase("Text", vec![field(9)]),
                tcase("Bytes", vec![field(byte_list_ty)]),
                tcase("BigInt", vec![field(11)]),
                tcase("Range", vec![field(3), field(3)]),
            ],
            is_reference: true,
            has_fields: true,
        });
        let value_list_ty = items.len() as u32;
        let value_ty = value_list_ty + 1;
        items.push(TypeDef {
            kind: TypeKind::List,
            parameters: vec![value_ty],
            result: 0,
            function: 0,
            capability: None,
            name_idx: None,
            name: None,
            fields: Vec::new(),
            cases: Vec::new(),
            is_reference: true,
            has_fields: false,
        });
        items.push(TypeDef {
            kind: TypeKind::Choice,
            parameters: Vec::new(),
            result: 0,
            function: 0,
            capability: None,
            name_idx: None,
            name: Some("ProtoValue".to_string()),
            fields: Vec::new(),
            cases: vec![
                tcase("Leaf", vec![field(scalar_ty)]),
                tcase("Compound", vec![field(value_list_ty)]),
                tcase("Variant", vec![field(3), field(value_list_ty)]),
            ],
            is_reference: true,
            has_fields: true,
        });
        let layouts = vec![
            LayoutDef {
                kind: LayoutKind::Case,
                ty: scalar_ty,
                case_index: 8,
                function: 0,
                fields: vec![8],
            },
            LayoutDef {
                kind: LayoutKind::Case,
                ty: scalar_ty,
                case_index: 12,
                function: 0,
                fields: vec![3, 3],
            },
            LayoutDef {
                kind: LayoutKind::Case,
                ty: value_ty,
                case_index: 0,
                function: 0,
                fields: vec![scalar_ty],
            },
            LayoutDef {
                kind: LayoutKind::Case,
                ty: value_ty,
                case_index: 2,
                function: 0,
                fields: vec![3, value_list_ty],
            },
        ];
        let table = TypeTable::finish(items, layouts).expect("protocol table");
        (table, value_ty)
    }

    fn build_service_types() -> (TypeTable, ServiceDef, [u32; 7]) {
        let mut items: Vec<TypeDef> = SCALAR_KINDS.iter().map(|&k| prim_td(k)).collect();
        let tuple_ty = items.len() as u32;
        items.push(TypeDef {
            kind: TypeKind::Tuple,
            parameters: vec![3, 9],
            result: 0,
            function: 0,
            capability: None,
            name_idx: None,
            name: None,
            fields: Vec::new(),
            cases: Vec::new(),
            is_reference: true,
            has_fields: true,
        });
        let list_ty = items.len() as u32;
        items.push(TypeDef {
            kind: TypeKind::List,
            parameters: vec![3],
            result: 0,
            function: 0,
            capability: None,
            name_idx: None,
            name: None,
            fields: Vec::new(),
            cases: Vec::new(),
            is_reference: true,
            has_fields: false,
        });
        let set_ty = items.len() as u32;
        items.push(TypeDef {
            kind: TypeKind::Set,
            parameters: vec![3],
            result: 0,
            function: 0,
            capability: None,
            name_idx: None,
            name: None,
            fields: Vec::new(),
            cases: Vec::new(),
            is_reference: true,
            has_fields: false,
        });
        let map_ty = items.len() as u32;
        items.push(TypeDef {
            kind: TypeKind::Map,
            parameters: vec![9, 3],
            result: 0,
            function: 0,
            capability: None,
            name_idx: None,
            name: None,
            fields: Vec::new(),
            cases: Vec::new(),
            is_reference: true,
            has_fields: false,
        });
        let record_ty = items.len() as u32;
        items.push(TypeDef {
            kind: TypeKind::Record,
            parameters: Vec::new(),
            result: 0,
            function: 0,
            capability: None,
            name_idx: None,
            name: Some("Rec".to_string()),
            fields: vec![field(3), field(9)],
            cases: Vec::new(),
            is_reference: true,
            has_fields: true,
        });
        let enum_ty = items.len() as u32;
        items.push(TypeDef {
            kind: TypeKind::Choice,
            parameters: Vec::new(),
            result: 0,
            function: 0,
            capability: None,
            name_idx: None,
            name: Some("MyEnum".to_string()),
            fields: Vec::new(),
            cases: vec![
                tcase("Empty", vec![]),
                tcase("One", vec![field(3)]),
                tcase("Two", vec![field(3), field(9)]),
            ],
            is_reference: true,
            has_fields: true,
        });
        let struct_choice_ty = items.len() as u32;
        items.push(TypeDef {
            kind: TypeKind::Choice,
            parameters: Vec::new(),
            result: 0,
            function: 0,
            capability: None,
            name_idx: None,
            name: Some("MyStruct".to_string()),
            fields: Vec::new(),
            cases: vec![tcase("MyStruct", vec![field(3), field(9)])],
            is_reference: true,
            has_fields: true,
        });

        let layouts = vec![
            LayoutDef {
                kind: LayoutKind::Tuple,
                ty: tuple_ty,
                case_index: 0,
                function: 0,
                fields: vec![3, 9],
            },
            LayoutDef {
                kind: LayoutKind::Record,
                ty: record_ty,
                case_index: 0,
                function: 0,
                fields: vec![3, 9],
            },
            LayoutDef {
                kind: LayoutKind::Case,
                ty: enum_ty,
                case_index: 2,
                function: 0,
                fields: vec![3, 9],
            },
            LayoutDef {
                kind: LayoutKind::Case,
                ty: struct_choice_ty,
                case_index: 0,
                function: 0,
                fields: vec![3, 9],
            },
        ];
        let table = TypeTable::finish(items, layouts).expect("service table");
        let descriptor = ServiceDef {
            module: 0,
            state_type: 3,
            start: 0,
            token_env: 0,
            tools: Vec::new(),
            timers: Vec::new(),
            shapes: vec![
                ServiceShape {
                    ty: enum_ty,
                    is_struct: false,
                    unnamed: vec![false, false, false],
                },
                ServiceShape {
                    ty: struct_choice_ty,
                    is_struct: true,
                    unnamed: vec![false],
                },
            ],
        };
        (
            table,
            descriptor,
            [
                tuple_ty,
                list_ty,
                set_ty,
                map_ty,
                record_ty,
                enum_ty,
                struct_choice_ty,
            ],
        )
    }

    #[test]
    fn value_bridge_roundtrips_all_scalars_composites_and_enforces_limits() {
        let (proto, value_ty) = build_protocol_types();
        let (
            svc,
            desc,
            [
                tuple_ty,
                list_ty,
                set_ty,
                map_ty,
                record_ty,
                enum_ty,
                struct_ty,
            ],
        ) = build_service_types();
        let svc_heap = Heap::new(8 * 1024 * 1024);
        let proto_heap = Heap::new(8 * 1024 * 1024);
        let dst_heap = Heap::new(8 * 1024 * 1024);

        let dec = svc_heap.decimal(420_000_000).expect("decimal");
        let txt = svc_heap.alloc_text("hello".to_string()).expect("text");
        let bytes = svc_heap.alloc_bytes(vec![1, 2, 3]).expect("bytes");
        let big = svc_heap
            .alloc_bigint(BigIntSign::Negative, vec![9, 8, 7])
            .expect("bigint");
        let range = svc_heap.range(2, 9).expect("range");

        let scalars: Vec<(u32, Value)> = vec![
            (0, Value::Unit),
            (1, Value::Bool(true)),
            (2, Value::Byte(77)),
            (3, Value::Int(-99)),
            (4, Value::Float(2.5)),
            (5, Value::Char('λ')),
            (6, Value::Time(1_234_567)),
            (7, Value::Duration(500)),
            (8, dec),
            (9, txt.clone()),
            (10, bytes),
            (11, big),
            (12, range),
        ];

        for (ty, val) in &scalars {
            let mut work = 10_000u64;
            let mut bridge = ValueBridge {
                protocol: &proto,
                service: &svc,
                descriptor: &desc,
                value_ty,
                work: Some(&mut work),
                node_limit: 128,
            };
            let packed = bridge
                .pack(&proto_heap, *ty, val, 1024)
                .expect("pack scalar");
            let unpacked = bridge
                .unpack(&dst_heap, *ty, &packed, 1024)
                .expect("unpack scalar");
            assert!(
                value_equal(&svc, dst_heap.hash_key(), *ty, val, &unpacked),
                "scalar roundtrip mismatch for ty {ty}"
            );
        }

        let tuple_val = svc_heap
            .construct(&svc, 0, vec![Value::Int(11), txt.clone()])
            .expect("tuple");
        let list_val = svc_heap
            .alloc_list(VecDeque::from(vec![Value::Int(1), Value::Int(2)]))
            .expect("list");
        let mut set = MoSet::new(3);
        set.add(&svc, &svc_heap, Value::Int(4)).expect("s1");
        set.add(&svc, &svc_heap, Value::Int(5)).expect("s2");
        let set_val = svc_heap.alloc_set(set).expect("set");
        let mut map = MoMap::new(9, 3);
        map.set(
            &svc,
            &svc_heap,
            svc_heap.alloc_text("k1".to_string()).expect("k1"),
            Value::Int(10),
        )
        .expect("m1");
        let map_val = svc_heap.alloc_map(map).expect("map");
        let record_val = svc_heap
            .construct(&svc, 1, vec![Value::Int(22), txt.clone()])
            .expect("record");
        let enum_empty = svc_heap.make_case(&svc, enum_ty, 0, vec![]).expect("enum0");
        let enum_one = svc_heap
            .make_case(&svc, enum_ty, 1, vec![Value::Int(33)])
            .expect("enum1");
        let enum_two = svc_heap
            .make_case(&svc, enum_ty, 2, vec![Value::Int(44), txt.clone()])
            .expect("enum2");
        let struct_val = svc_heap
            .make_case(&svc, struct_ty, 0, vec![Value::Int(55), txt.clone()])
            .expect("struct");

        let composites: Vec<(u32, Value)> = vec![
            (tuple_ty, tuple_val),
            (list_ty, list_val),
            (set_ty, set_val),
            (map_ty, map_val),
            (record_ty, record_val),
            (enum_ty, enum_empty),
            (enum_ty, enum_one),
            (enum_ty, enum_two),
            (struct_ty, struct_val),
        ];

        for (ty, val) in &composites {
            let mut work = 10_000u64;
            let mut bridge = ValueBridge {
                protocol: &proto,
                service: &svc,
                descriptor: &desc,
                value_ty,
                work: Some(&mut work),
                node_limit: 128,
            };
            let packed = bridge
                .pack(&proto_heap, *ty, val, 1024)
                .expect("pack composite");
            let unpacked = bridge
                .unpack(&dst_heap, *ty, &packed, 1024)
                .expect("unpack composite");
            assert!(
                value_equal(&svc, dst_heap.hash_key(), *ty, val, &unpacked),
                "composite roundtrip mismatch for ty {ty}"
            );
        }

        let mut zero_work = 0u64;
        let mut no_budget = ValueBridge {
            protocol: &proto,
            service: &svc,
            descriptor: &desc,
            value_ty,
            work: Some(&mut zero_work),
            node_limit: 128,
        };
        assert_eq!(
            no_budget.pack(&proto_heap, 3, &Value::Int(1), 1024).err(),
            Some(ValueBridgeStatus::Limit)
        );

        let mut tiny_nodes = ValueBridge {
            protocol: &proto,
            service: &svc,
            descriptor: &desc,
            value_ty,
            work: None,
            node_limit: 1,
        };
        assert_eq!(
            tiny_nodes
                .pack(&proto_heap, composites[1].0, &composites[1].1, 1024)
                .err(),
            Some(ValueBridgeStatus::Limit)
        );

        let mut unlimited = ValueBridge {
            protocol: &proto,
            service: &svc,
            descriptor: &desc,
            value_ty,
            work: None,
            node_limit: 0,
        };
        assert_eq!(
            unlimited.pack(&proto_heap, 9, &txt, 2).err(),
            Some(ValueBridgeStatus::Limit)
        );
        let packed_int = unlimited
            .pack(&proto_heap, 3, &Value::Int(7), 1024)
            .expect("pack int");
        assert_eq!(
            unlimited.unpack(&dst_heap, 9, &packed_int, 1024).err(),
            Some(ValueBridgeStatus::Invalid)
        );
        assert_eq!(
            unlimited
                .unpack(&dst_heap, list_ty, &packed_int, 1024)
                .err(),
            Some(ValueBridgeStatus::Invalid)
        );
        assert_eq!(
            unlimited
                .unpack(&dst_heap, enum_ty, &packed_int, 1024)
                .err(),
            Some(ValueBridgeStatus::Invalid)
        );

        let dup_list = proto_heap
            .alloc_list(VecDeque::from(vec![packed_int.clone(), packed_int.clone()]))
            .expect("dup list");
        let dup_compound = proto_heap
            .make_case(&proto, value_ty, 1, vec![dup_list])
            .expect("dup compound");
        assert_eq!(
            unlimited
                .unpack(&dst_heap, set_ty, &dup_compound, 1024)
                .err(),
            Some(ValueBridgeStatus::Invalid)
        );

        let odd_list = proto_heap
            .alloc_list(VecDeque::from(vec![packed_int.clone()]))
            .expect("odd list");
        let odd_compound = proto_heap
            .make_case(&proto, value_ty, 1, vec![odd_list])
            .expect("odd compound");
        assert_eq!(
            unlimited
                .unpack(&dst_heap, map_ty, &odd_compound, 1024)
                .err(),
            Some(ValueBridgeStatus::Invalid)
        );
        assert_eq!(
            unlimited
                .unpack(&dst_heap, record_ty, &odd_compound, 1024)
                .err(),
            Some(ValueBridgeStatus::Invalid)
        );
        assert_eq!(
            unlimited
                .unpack(&dst_heap, tuple_ty, &odd_compound, 1024)
                .err(),
            Some(ValueBridgeStatus::Invalid)
        );

        let bad_variant_tag = proto_heap
            .make_case(
                &proto,
                value_ty,
                2,
                vec![
                    Value::Int(99),
                    proto_heap.alloc_list(VecDeque::new()).expect("empty"),
                ],
            )
            .expect("bad variant");
        assert_eq!(
            unlimited
                .unpack(&dst_heap, enum_ty, &bad_variant_tag, 1024)
                .err(),
            Some(ValueBridgeStatus::Invalid)
        );
    }
}
