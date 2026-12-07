#![forbid(unsafe_code)]

use std::sync::OnceLock;

use mo_bytecode::{
    BytecodeFile, CaseShape, ConstantValue, FunctionKind, OPCODE_MASK, OPCODE_VARIABLE_SHIFT,
    ParamOwnership, TypeKind,
};
use mo_def::{Opcode, PrimId};

use crate::frame_size_bytes;

#[derive(Clone, Copy)]
struct DecodedInst {
    op: Opcode,
    operands: [u16; 3],
}

const _: () = assert!(size_of::<DecodedInst>() == 8);

#[derive(Clone, Copy)]
pub(crate) enum LeafIntOp {
    Add(i64),
    Sub(i64),
    Mul(i64),
}

#[derive(Clone, Copy)]
pub(crate) struct MapUpdateLeaf {
    pub(crate) none_base_steps: u8,
    pub(crate) some_base_steps: u8,
}

#[derive(Clone, Copy)]
pub(crate) enum ParamCopy {
    Int,
    Bool,
    OwnedRef,
    BorrowedRef,
    Other,
}

#[derive(Clone, Copy)]
pub(crate) enum MoveKind {
    Int = 0,
    Val = 1,
    Ref = 2,
}

impl MoveKind {
    #[inline]
    pub(crate) fn from_bits(bits: u8) -> Self {
        match bits {
            0 => Self::Int,
            1 => Self::Val,
            _ => Self::Ref,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CmpOp {
    Eq,
    Lt,
    Le,
}

#[derive(Clone, Copy)]
pub(crate) enum FastOp {
    AddInt {
        dst: u16,
        a: u16,
        b: u16,
    },
    SubInt {
        dst: u16,
        a: u16,
        b: u16,
    },
    MulInt {
        dst: u16,
        a: u16,
        b: u16,
    },
    DivInt {
        dst: u16,
        a: u16,
        b: u16,
    },
    RemInt {
        dst: u16,
        a: u16,
        b: u16,
    },
    NegInt {
        dst: u16,
        src: u16,
    },
    EqInt {
        dst: u16,
        a: u16,
        b: u16,
    },
    LtInt {
        dst: u16,
        a: u16,
        b: u16,
    },
    LeInt {
        dst: u16,
        a: u16,
        b: u16,
    },
    ConstAddInt {
        c_dst: u16,
        dst: u16,
        lhs: u16,
        imm: i64,
    },
    ConstRemInt {
        c_dst: u16,
        dst: u16,
        lhs: u16,
        imm: i64,
    },
    CompareBranch {
        cmp: CmpOp,
        dst: u16,
        a: u16,
        b: u16,
        t_ip: u32,
        f_ip: u32,
    },
    AddConst {
        dst: u16,
        a: u16,
        b: u16,
        c_dst: u16,
        imm: i64,
    },
    MoveInt {
        dst: u16,
        src: u16,
    },
    MoveVal {
        dst: u16,
        src: u16,
    },
    MoveRef {
        dst: u16,
        src: u16,
    },
    MovePair {
        d0: u16,
        s0: u16,
        d1: u16,
        s1: u16,
        flags: u8,
    },
    MovePairJump {
        d0: u16,
        s0: u16,
        d1: u16,
        s1: u16,
        flags: u8,
        target_ip: u32,
    },
    MoveQuadJump {
        extra_idx: u32,
        target_ip: u32,
    },
    LoopStepJump {
        extra_idx: u32,
        steps: u16,
        target_ip: u32,
    },
    InitRunJump {
        start: u32,
        count: u16,
        target_ip: u32,
    },
    Clear {
        reg: u16,
    },
    ClearRun {
        start: u32,
        count: u16,
        unique: u16,
    },
    ClearRunJump {
        start: u32,
        count: u16,
        unique: u16,
        target_ip: u32,
    },
    Dup {
        dst: u16,
        src: u16,
        dst_ref: bool,
    },
    DropReg {
        reg: u16,
        is_ref: bool,
    },
    ConstInt {
        dst: u16,
        val: i64,
    },
    ConstBool {
        dst: u16,
        val: bool,
    },
    ConstOther {
        dst: u16,
        k: u32,
        dst_ref: bool,
    },
    ConstDup {
        dst0: u16,
        dst1: u16,
        k: u32,
        dst_ref: bool,
    },
    MakeCaseEmpty {
        dst: u16,
        tag: u16,
    },
    Jump {
        target_ip: u32,
    },
    Branch {
        cond: u16,
        t_ip: u32,
        f_ip: u32,
    },
    Switch {
        scrut: u16,
        start: u32,
        count: u16,
    },
    CaseFieldInline {
        dst: u16,
        src: u16,
        kind: TypeKind,
    },
    CaseFieldRef {
        dst: u16,
        src: u16,
    },
    CaseFieldBoxed {
        dst: u16,
        src: u16,
        field: u16,
        dst_ref: bool,
    },
    CallDirect {
        dst: u16,
        callee: u32,
        arg_start: u32,
        arg_count: u16,
    },
    CallClosure {
        dst: u16,
        target: u16,
        arg_start: u32,
        arg_count: u16,
    },
    Ret {
        reg: u16,
        copy: ParamCopy,
    },
    PrimListAppend {
        dst: u16,
        list: u16,
        elem: u16,
        elem_ref: bool,
    },
    PrimListGet {
        dst: u16,
        list: u16,
        idx: u16,
        result_ty: u32,
        shape: CaseShape,
    },
    PrimListGetBranch {
        dst: u16,
        list: u16,
        idx: u16,
        extra_idx: u32,
        shape: CaseShape,
    },
    PrimListGetUnpack {
        dst: u16,
        list: u16,
        idx: u16,
        extra_idx: u32,
        shape: CaseShape,
    },
    PrimListSize {
        dst: u16,
        list: u16,
    },
    PrimMapGet {
        dst: u16,
        map: u16,
        key: u16,
        result_ty: u32,
        shape: CaseShape,
    },
    PrimMapGetBranch {
        dst: u16,
        map: u16,
        key: u16,
        extra_idx: u32,
        shape: CaseShape,
    },
    PrimMapGetUnpack {
        dst: u16,
        map: u16,
        key: u16,
        extra_idx: u32,
        shape: CaseShape,
    },
    PrimMapSet {
        dst: u16,
        map: u16,
        key: u16,
        val: u16,
        key_ref: bool,
        val_ref: bool,
    },
    PrimMapSize {
        dst: u16,
        map: u16,
    },
    PrimTextByteCount {
        dst: u16,
        text: u16,
    },
    PrimTextTrim {
        dst: u16,
        text: u16,
        mode: u8,
    },
    PrimTextAsciiCase {
        dst: u16,
        text: u16,
        upper: bool,
    },
    PrimTextReplace {
        dst: u16,
        text: u16,
        pat: u16,
        rep: u16,
    },
    PrimTextWords {
        dst: u16,
        text: u16,
    },
    Generic,
}

const _: () = assert!(size_of::<FastOp>() <= 24);

#[derive(Clone, Copy)]
struct Metadata {
    pc: u32,
    fixed: u8,
    variable: u16,
    inline: bool,
}

pub(crate) struct DecodedCache {
    slots: Box<[OnceLock<DecodedFunction>]>,
}

impl DecodedCache {
    pub(crate) fn new(function_count: usize) -> Self {
        let mut slots = Vec::with_capacity(function_count);
        for _ in 0..function_count {
            slots.push(OnceLock::new());
        }
        Self {
            slots: slots.into_boxed_slice(),
        }
    }

    #[inline]
    pub(crate) fn get(&self, file: &BytecodeFile, fn_idx: usize) -> &DecodedFunction {
        self.slots[fn_idx].get_or_init(|| DecodedFunction::build_one(file, &file.functions[fn_idx]))
    }
}

pub(crate) struct DecodedFunction {
    pub(crate) by_pc: Box<[u32]>,
    pub(crate) pcs: Box<[u32]>,
    pub(crate) is_ref: Box<[bool]>,
    pub(crate) drop_regs: Box<[u16]>,
    pub(crate) param_copy: Box<[ParamCopy]>,
    pub(crate) reg_count: usize,
    pub(crate) frame_bytes: usize,
    pub(crate) leaf_int_op: Option<(LeafIntOp, u8)>,
    pub(crate) map_update_leaf: Option<MapUpdateLeaf>,
    pub(crate) fast: Box<[FastOp]>,
    pub(crate) extra: Box<[u32]>,
    instructions: Box<[DecodedInst]>,
    metadata: Box<[Metadata]>,
}

pub(crate) struct DecodedInstruction {
    pub(crate) op: Opcode,
    pub(crate) inline: Option<[u32; 3]>,
    pub(crate) fixed: usize,
    pub(crate) variable: usize,
    pub(crate) next_pc: u32,
}

fn reg_u16(word: u32) -> Option<u16> {
    u16::try_from(word).ok()
}

fn has_duplicate_u32(slice: &[u32]) -> bool {
    for (i, &x) in slice.iter().enumerate() {
        if slice[i + 1..].contains(&x) {
            return true;
        }
    }
    false
}

impl DecodedFunction {
    pub(crate) fn build_one(file: &BytecodeFile, function: &mo_bytecode::FunctionDef) -> Self {
        let code = &function.code;
        let reg_count = function.register_types.len();
        assert!(
            reg_count <= usize::from(u16::MAX),
            "function register count exceeds u16::MAX"
        );
        let is_ref: Box<[bool]> = function
            .register_types
            .iter()
            .map(|&ty| file.types.is_reference(ty))
            .collect();
        let drop_regs: Box<[u16]> = function
            .register_types
            .iter()
            .enumerate()
            .filter_map(|(i, &ty)| {
                let needs_drop = file.types.is_reference(ty)
                    || !matches!(
                        file.types.get(ty).kind,
                        TypeKind::Unit
                            | TypeKind::Bool
                            | TypeKind::Byte
                            | TypeKind::Int
                            | TypeKind::Float
                            | TypeKind::Char
                            | TypeKind::Time
                            | TypeKind::Duration
                    );
                needs_drop.then_some(i as u16)
            })
            .collect();
        let param_copy: Box<[ParamCopy]> = function
            .parameters
            .iter()
            .map(|p| {
                if file.types.is_reference(p.ty) {
                    match p.ownership {
                        ParamOwnership::Owned => ParamCopy::OwnedRef,
                        ParamOwnership::Borrowed => ParamCopy::BorrowedRef,
                    }
                } else {
                    match file.types.get(p.ty).kind {
                        TypeKind::Int => ParamCopy::Int,
                        TypeKind::Bool => ParamCopy::Bool,
                        _ => ParamCopy::Other,
                    }
                }
            })
            .collect();

        let mut by_pc = vec![u32::MAX; code.len()];
        let mut pcs = Vec::new();
        let mut instructions = Vec::new();
        let mut metadata: Vec<Metadata> = Vec::new();
        let mut pc = 0;
        while pc < code.len() {
            let head = code[pc];
            let Some(info) = Opcode::find(head & OPCODE_MASK) else {
                unreachable!("verified bytecode contains known opcodes")
            };
            let variable = (head >> OPCODE_VARIABLE_SHIFT) as u16;
            let fixed = usize::from(info.fixed_count);
            let words = &code[pc + 1..pc + 1 + fixed];
            let inline = variable == 0
                && fixed <= 3
                && words.iter().all(|word| u16::try_from(*word).is_ok());
            let mut operands = [0; 3];
            if inline {
                for (operand, word) in operands.iter_mut().zip(words) {
                    *operand = *word as u16;
                }
            }
            by_pc[pc] = instructions.len() as u32;
            pcs.push(pc as u32);
            instructions.push(DecodedInst {
                op: info.opcode,
                operands,
            });
            metadata.push(Metadata {
                pc: pc as u32,
                fixed: info.fixed_count,
                variable,
                inline,
            });
            pc += 1 + fixed + usize::from(variable);
        }

        let count = instructions.len();
        let mut extra: Vec<u32> = Vec::new();
        let mut fast = Vec::with_capacity(count);
        for idx in 0..count {
            let meta = metadata[idx];
            let op = instructions[idx].op;
            let a = &code[meta.pc as usize + 1..];
            let var_count = usize::from(meta.variable);
            let fop = Self::decode_fast_single(
                file, function, &is_ref, &by_pc, op, a, var_count, &mut extra,
            );
            fast.push(fop);
        }

        Self::apply_fast_fusions(&is_ref, &mut fast, &mut extra);

        let leaf_int_op = if function.parameters.len() == 1
            && function.capture_types.is_empty()
            && file.types.get(function.parameters[0].ty).kind == TypeKind::Int
            && file.types.get(function.result_type).kind == TypeKind::Int
        {
            let ret_and_cost = if fast.len() == 3 {
                Some((fast[2], 4u8))
            } else if function.kind == FunctionKind::Closure
                && fast.len() == 4
                && matches!(fast[2], FastOp::DropReg { reg: 1, .. })
            {
                Some((fast[3], 5u8))
            } else {
                None
            };
            ret_and_cost.and_then(|(ret_op, cost)| {
                let op = match (fast[0], ret_op) {
                    (
                        FastOp::ConstAddInt {
                            lhs: 0, dst, imm, ..
                        },
                        FastOp::Ret {
                            reg,
                            copy: ParamCopy::Int,
                        },
                    ) if reg == dst => Some(LeafIntOp::Add(imm)),
                    _ => match (fast[0], fast[1], ret_op) {
                        (
                            FastOp::ConstInt {
                                dst: c_dst,
                                val: imm,
                            },
                            FastOp::SubInt { dst, a: 0, b },
                            FastOp::Ret {
                                reg,
                                copy: ParamCopy::Int,
                            },
                        ) if c_dst != 0 && b == c_dst && reg == dst => Some(LeafIntOp::Sub(imm)),
                        (
                            FastOp::ConstInt {
                                dst: c_dst,
                                val: imm,
                            },
                            FastOp::MulInt { dst, a, b },
                            FastOp::Ret {
                                reg,
                                copy: ParamCopy::Int,
                            },
                        ) if c_dst != 0
                            && ((a == 0 && b == c_dst) || (b == 0 && a == c_dst))
                            && reg == dst =>
                        {
                            Some(LeafIntOp::Mul(imm))
                        }
                        _ => None,
                    },
                };
                op.map(|leaf| (leaf, cost))
            })
        } else {
            None
        };

        let map_update_leaf = Self::detect_map_update_leaf(file, function, &fast, &extra);

        Self {
            by_pc: by_pc.into_boxed_slice(),
            pcs: pcs.into_boxed_slice(),
            is_ref,
            drop_regs,
            param_copy,
            reg_count,
            frame_bytes: frame_size_bytes(reg_count),
            leaf_int_op,
            map_update_leaf,
            fast: fast.into_boxed_slice(),
            extra: extra.into_boxed_slice(),
            instructions: instructions.into_boxed_slice(),
            metadata: metadata.into_boxed_slice(),
        }
    }

    fn detect_map_update_leaf(
        file: &BytecodeFile,
        function: &mo_bytecode::FunctionDef,
        fast: &[FastOp],
        extra: &[u32],
    ) -> Option<MapUpdateLeaf> {
        if function.kind != FunctionKind::Function || function.parameters.len() != 4 {
            return None;
        }
        let p0 = function.parameters[0];
        let p1 = function.parameters[1];
        let p2 = function.parameters[2];
        let p3 = function.parameters[3];
        if p0.ownership != ParamOwnership::Owned
            || p3.ownership != ParamOwnership::Owned
            || function.result_type != p0.ty
        {
            return None;
        }
        let map_ty = file.types.get(p0.ty);
        if map_ty.kind != TypeKind::Map
            || map_ty.parameters.len() != 2
            || file.types.get(map_ty.parameters[0]).kind != TypeKind::Int
            || file.types.get(map_ty.parameters[1]).kind != TypeKind::Int
        {
            return None;
        }
        if file.types.get(p1.ty).kind != TypeKind::Int
            || file.types.get(p2.ty).kind != TypeKind::Int
        {
            return None;
        }
        let fn_ty = file.types.get(p3.ty);
        if fn_ty.kind != TypeKind::Function
            || fn_ty.parameters.len() != 1
            || file.types.get(fn_ty.parameters[0]).kind != TypeKind::Int
            || file.types.get(fn_ty.result).kind != TypeKind::Int
        {
            return None;
        }
        let FastOp::InitRunJump {
            start: init_start,
            count: init_count,
            target_ip: get_ip,
        } = *fast.first()?
        else {
            return None;
        };
        let init_slice =
            extra.get(init_start as usize..init_start as usize + usize::from(init_count))?;
        if init_slice.iter().any(|&word| (word & 0xffff) <= 3) {
            return None;
        }
        let FastOp::PrimMapGetUnpack {
            map: 0,
            key: 1,
            extra_idx,
            shape: CaseShape::Inline,
            ..
        } = *fast.get(get_ip as usize)?
        else {
            return None;
        };
        let ei = extra_idx as usize;
        let none_ip = *extra.get(ei + 1)? as usize;
        let some_ip = *extra.get(ei + 2)? as usize;
        let field_dst = *extra.get(ei + 3)? as u16;
        let is_ref_field = *extra.get(ei + 4)? != 0;
        if is_ref_field {
            return None;
        }
        let FastOp::MovePairJump {
            d0: nd0,
            s0: 2,
            d1: cur_reg,
            s1: ns1,
            target_ip: call_ip,
            ..
        } = *fast.get(none_ip)?
        else {
            return None;
        };
        if ns1 != nd0 {
            return None;
        }
        let FastOp::MovePairJump {
            d0: sd0,
            s0: ss0,
            d1: cur_reg2,
            s1: ss1,
            target_ip: call_ip2,
            ..
        } = *fast.get(some_ip + 1)?
        else {
            return None;
        };
        if ss0 != field_dst || ss1 != sd0 || cur_reg2 != cur_reg || call_ip2 != call_ip {
            return None;
        }
        let ci = call_ip as usize;
        let FastOp::MoveInt {
            dst: arg_reg,
            src: m_src,
        } = *fast.get(ci)?
        else {
            return None;
        };
        if m_src != cur_reg {
            return None;
        }
        let FastOp::CallClosure {
            dst: res_reg,
            target: 3,
            arg_start,
            arg_count: 1,
        } = *fast.get(ci + 1)?
        else {
            return None;
        };
        if *extra.get(arg_start as usize)? != u32::from(arg_reg) {
            return None;
        }
        let FastOp::MoveInt {
            dst: val_reg,
            src: v_src,
        } = *fast.get(ci + 2)?
        else {
            return None;
        };
        if v_src != res_reg {
            return None;
        }
        let FastOp::PrimMapSet {
            dst: ret_reg,
            map: 0,
            key: 1,
            val: set_val,
            key_ref: false,
            val_ref: false,
        } = *fast.get(ci + 3)?
        else {
            return None;
        };
        if set_val != val_reg {
            return None;
        }
        let FastOp::Ret {
            reg: r_reg,
            copy: ParamCopy::OwnedRef,
        } = *fast.get(ci + 4)?
        else {
            return None;
        };
        if r_reg != ret_reg {
            return None;
        }
        if [field_dst, nd0, sd0, cur_reg, arg_reg, res_reg, val_reg].contains(&1) {
            return None;
        }
        let none_base = u8::try_from(u32::from(init_count) + 11).ok()?;
        let some_base = none_base.checked_add(1)?;
        Some(MapUpdateLeaf {
            none_base_steps: none_base,
            some_base_steps: some_base,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "single-instruction fast decoder needs file, function, register flags, jump map, opcode, operands, and extra pool"
    )]
    fn decode_fast_single(
        file: &BytecodeFile,
        function: &mo_bytecode::FunctionDef,
        is_ref: &[bool],
        by_pc: &[u32],
        op: Opcode,
        a: &[u32],
        var_count: usize,
        extra: &mut Vec<u32>,
    ) -> FastOp {
        match op {
            Opcode::AddInt => match (reg_u16(a[0]), reg_u16(a[1]), reg_u16(a[2])) {
                (Some(dst), Some(x), Some(y)) => FastOp::AddInt { dst, a: x, b: y },
                _ => FastOp::Generic,
            },
            Opcode::SubInt => match (reg_u16(a[0]), reg_u16(a[1]), reg_u16(a[2])) {
                (Some(dst), Some(x), Some(y)) => FastOp::SubInt { dst, a: x, b: y },
                _ => FastOp::Generic,
            },
            Opcode::MulInt => match (reg_u16(a[0]), reg_u16(a[1]), reg_u16(a[2])) {
                (Some(dst), Some(x), Some(y)) => FastOp::MulInt { dst, a: x, b: y },
                _ => FastOp::Generic,
            },
            Opcode::DivInt => match (reg_u16(a[0]), reg_u16(a[1]), reg_u16(a[2])) {
                (Some(dst), Some(x), Some(y)) => FastOp::DivInt { dst, a: x, b: y },
                _ => FastOp::Generic,
            },
            Opcode::RemInt => match (reg_u16(a[0]), reg_u16(a[1]), reg_u16(a[2])) {
                (Some(dst), Some(x), Some(y)) => FastOp::RemInt { dst, a: x, b: y },
                _ => FastOp::Generic,
            },
            Opcode::NegInt => match (reg_u16(a[0]), reg_u16(a[1])) {
                (Some(dst), Some(src)) => FastOp::NegInt { dst, src },
                _ => FastOp::Generic,
            },
            Opcode::EqInt => match (reg_u16(a[0]), reg_u16(a[1]), reg_u16(a[2])) {
                (Some(dst), Some(x), Some(y)) => FastOp::EqInt { dst, a: x, b: y },
                _ => FastOp::Generic,
            },
            Opcode::LtInt => match (reg_u16(a[0]), reg_u16(a[1]), reg_u16(a[2])) {
                (Some(dst), Some(x), Some(y)) => FastOp::LtInt { dst, a: x, b: y },
                _ => FastOp::Generic,
            },
            Opcode::LeInt => match (reg_u16(a[0]), reg_u16(a[1]), reg_u16(a[2])) {
                (Some(dst), Some(x), Some(y)) => FastOp::LeInt { dst, a: x, b: y },
                _ => FastOp::Generic,
            },
            Opcode::Move => match (reg_u16(a[0]), reg_u16(a[1])) {
                (Some(dst), Some(src)) => {
                    if is_ref[src as usize] {
                        FastOp::MoveRef { dst, src }
                    } else if file.types.get(function.register_types[src as usize]).kind
                        == TypeKind::Int
                    {
                        FastOp::MoveInt { dst, src }
                    } else {
                        FastOp::MoveVal { dst, src }
                    }
                }
                _ => FastOp::Generic,
            },
            Opcode::Clear => match reg_u16(a[0]) {
                Some(reg) => FastOp::Clear { reg },
                None => FastOp::Generic,
            },
            Opcode::Dup => match (reg_u16(a[0]), reg_u16(a[1])) {
                (Some(dst), Some(src)) => FastOp::Dup {
                    dst,
                    src,
                    dst_ref: is_ref[dst as usize],
                },
                _ => FastOp::Generic,
            },
            Opcode::Drop => match reg_u16(a[0]) {
                Some(reg) => FastOp::DropReg {
                    reg,
                    is_ref: is_ref[reg as usize],
                },
                None => FastOp::Generic,
            },
            Opcode::Const => match reg_u16(a[0]) {
                Some(dst) => {
                    let k = a[1];
                    let c = &file.constants[k as usize];
                    match (&c.value, file.types.get(c.ty).kind) {
                        (ConstantValue::Immediate64(bytes), TypeKind::Int) => FastOp::ConstInt {
                            dst,
                            val: i64::from_le_bytes(*bytes),
                        },
                        (ConstantValue::Immediate64(bytes), TypeKind::Bool) => FastOp::ConstBool {
                            dst,
                            val: bytes[0] != 0,
                        },
                        _ => FastOp::ConstOther {
                            dst,
                            k,
                            dst_ref: is_ref[dst as usize],
                        },
                    }
                }
                None => FastOp::Generic,
            },
            Opcode::MakeCase if var_count == 0 => {
                let ty = a[1];
                let tag = a[2];
                if file.types.case_shape(ty, tag) == CaseShape::Empty {
                    match (reg_u16(a[0]), u16::try_from(tag).ok()) {
                        (Some(dst), Some(tag_u16)) => FastOp::MakeCaseEmpty { dst, tag: tag_u16 },
                        _ => FastOp::Generic,
                    }
                } else {
                    FastOp::Generic
                }
            }
            Opcode::Jump => FastOp::Jump {
                target_ip: by_pc[a[0] as usize],
            },
            Opcode::Branch => match reg_u16(a[0]) {
                Some(cond) => FastOp::Branch {
                    cond,
                    t_ip: by_pc[a[1] as usize],
                    f_ip: by_pc[a[2] as usize],
                },
                None => FastOp::Generic,
            },
            Opcode::Switch => match (reg_u16(a[0]), u16::try_from(var_count).ok()) {
                (Some(scrut), Some(count)) => {
                    let start = extra.len() as u32;
                    for &target_pc in &a[1..1 + var_count] {
                        extra.push(by_pc[target_pc as usize]);
                    }
                    FastOp::Switch {
                        scrut,
                        start,
                        count,
                    }
                }
                _ => FastOp::Generic,
            },
            Opcode::CaseField => match (reg_u16(a[0]), reg_u16(a[1]), u16::try_from(a[3]).ok()) {
                (Some(dst), Some(src), Some(field)) => {
                    let ty = function.register_types[src as usize];
                    let case_idx = a[2];
                    match file.types.case_shape(ty, case_idx) {
                        CaseShape::Inline => {
                            let fty = file.types.get(ty).cases[case_idx as usize].fields[0].ty;
                            FastOp::CaseFieldInline {
                                dst,
                                src,
                                kind: file.types.get(fty).kind,
                            }
                        }
                        CaseShape::Ref => FastOp::CaseFieldRef { dst, src },
                        CaseShape::Boxed => FastOp::CaseFieldBoxed {
                            dst,
                            src,
                            field,
                            dst_ref: is_ref[dst as usize],
                        },
                        CaseShape::Empty => FastOp::Generic,
                    }
                }
                _ => FastOp::Generic,
            },
            Opcode::Call => {
                let arg_regs = &a[2..2 + var_count];
                match (reg_u16(a[0]), u16::try_from(var_count).ok()) {
                    (Some(dst), Some(arg_count)) if !has_duplicate_u32(arg_regs) => {
                        let arg_start = extra.len() as u32;
                        extra.extend_from_slice(arg_regs);
                        FastOp::CallDirect {
                            dst,
                            callee: a[1],
                            arg_start,
                            arg_count,
                        }
                    }
                    _ => FastOp::Generic,
                }
            }
            Opcode::CallClosure => {
                let arg_regs = &a[2..2 + var_count];
                match (reg_u16(a[0]), reg_u16(a[1]), u16::try_from(var_count).ok()) {
                    (Some(dst), Some(target), Some(arg_count))
                        if !has_duplicate_u32(arg_regs) && !arg_regs.contains(&a[1]) =>
                    {
                        let arg_start = extra.len() as u32;
                        extra.extend_from_slice(arg_regs);
                        FastOp::CallClosure {
                            dst,
                            target,
                            arg_start,
                            arg_count,
                        }
                    }
                    _ => FastOp::Generic,
                }
            }
            Opcode::Ret => match reg_u16(a[0]) {
                Some(reg) => {
                    let copy = if is_ref[reg as usize] {
                        ParamCopy::OwnedRef
                    } else {
                        match file.types.get(function.register_types[reg as usize]).kind {
                            TypeKind::Int => ParamCopy::Int,
                            TypeKind::Bool => ParamCopy::Bool,
                            _ => ParamCopy::Other,
                        }
                    };
                    FastOp::Ret { reg, copy }
                }
                None => FastOp::Generic,
            },
            Opcode::Prim => Self::decode_fast_prim(file, is_ref, a, var_count),
            _ => FastOp::Generic,
        }
    }

    fn decode_fast_prim(
        file: &BytecodeFile,
        is_ref: &[bool],
        a: &[u32],
        var_count: usize,
    ) -> FastOp {
        let Some(prim) = PrimId::from_u32(a[1]) else {
            return FastOp::Generic;
        };
        let sig_ty = a[2];
        let result_ty = file.types.get(sig_ty).result;
        let arg_regs = &a[3..3 + var_count];
        match prim {
            PrimId::ListAppend if var_count == 2 && arg_regs[0] != arg_regs[1] => {
                match (reg_u16(a[0]), reg_u16(arg_regs[0]), reg_u16(arg_regs[1])) {
                    (Some(dst), Some(list), Some(elem)) => FastOp::PrimListAppend {
                        dst,
                        list,
                        elem,
                        elem_ref: is_ref[elem as usize],
                    },
                    _ => FastOp::Generic,
                }
            }
            PrimId::ListGet if var_count == 2 => {
                match (reg_u16(a[0]), reg_u16(arg_regs[0]), reg_u16(arg_regs[1])) {
                    (Some(dst), Some(list), Some(idx)) => FastOp::PrimListGet {
                        dst,
                        list,
                        idx,
                        result_ty,
                        shape: file.types.case_shape(result_ty, 1),
                    },
                    _ => FastOp::Generic,
                }
            }
            PrimId::ListSize if var_count == 1 => match (reg_u16(a[0]), reg_u16(arg_regs[0])) {
                (Some(dst), Some(list)) => FastOp::PrimListSize { dst, list },
                _ => FastOp::Generic,
            },
            PrimId::MapGet if var_count == 2 => {
                match (reg_u16(a[0]), reg_u16(arg_regs[0]), reg_u16(arg_regs[1])) {
                    (Some(dst), Some(map), Some(key)) => FastOp::PrimMapGet {
                        dst,
                        map,
                        key,
                        result_ty,
                        shape: file.types.case_shape(result_ty, 1),
                    },
                    _ => FastOp::Generic,
                }
            }
            PrimId::MapSet
                if var_count == 3
                    && arg_regs[0] != arg_regs[1]
                    && arg_regs[0] != arg_regs[2]
                    && arg_regs[1] != arg_regs[2] =>
            {
                match (
                    reg_u16(a[0]),
                    reg_u16(arg_regs[0]),
                    reg_u16(arg_regs[1]),
                    reg_u16(arg_regs[2]),
                ) {
                    (Some(dst), Some(map), Some(key), Some(val)) => FastOp::PrimMapSet {
                        dst,
                        map,
                        key,
                        val,
                        key_ref: is_ref[key as usize],
                        val_ref: is_ref[val as usize],
                    },
                    _ => FastOp::Generic,
                }
            }
            PrimId::MapSize if var_count == 1 => match (reg_u16(a[0]), reg_u16(arg_regs[0])) {
                (Some(dst), Some(map)) => FastOp::PrimMapSize { dst, map },
                _ => FastOp::Generic,
            },
            PrimId::TextByteCount if var_count == 1 => {
                match (reg_u16(a[0]), reg_u16(arg_regs[0])) {
                    (Some(dst), Some(text)) => FastOp::PrimTextByteCount { dst, text },
                    _ => FastOp::Generic,
                }
            }
            PrimId::TextTrim | PrimId::TextTrimStart | PrimId::TextTrimEnd if var_count == 1 => {
                match (reg_u16(a[0]), reg_u16(arg_regs[0])) {
                    (Some(dst), Some(text)) => FastOp::PrimTextTrim {
                        dst,
                        text,
                        mode: match prim {
                            PrimId::TextTrim => 0,
                            PrimId::TextTrimStart => 1,
                            PrimId::TextTrimEnd => 2,
                            _ => unreachable!(),
                        },
                    },
                    _ => FastOp::Generic,
                }
            }
            PrimId::TextAsciiLowercase | PrimId::TextAsciiUppercase if var_count == 1 => {
                match (reg_u16(a[0]), reg_u16(arg_regs[0])) {
                    (Some(dst), Some(text)) => FastOp::PrimTextAsciiCase {
                        dst,
                        text,
                        upper: prim == PrimId::TextAsciiUppercase,
                    },
                    _ => FastOp::Generic,
                }
            }
            PrimId::TextReplace
                if var_count == 3 && arg_regs[0] != arg_regs[1] && arg_regs[0] != arg_regs[2] =>
            {
                match (
                    reg_u16(a[0]),
                    reg_u16(arg_regs[0]),
                    reg_u16(arg_regs[1]),
                    reg_u16(arg_regs[2]),
                ) {
                    (Some(dst), Some(text), Some(pat), Some(rep)) => FastOp::PrimTextReplace {
                        dst,
                        text,
                        pat,
                        rep,
                    },
                    _ => FastOp::Generic,
                }
            }
            PrimId::TextWords if var_count == 1 => match (reg_u16(a[0]), reg_u16(arg_regs[0])) {
                (Some(dst), Some(text)) => FastOp::PrimTextWords { dst, text },
                _ => FastOp::Generic,
            },
            _ => FastOp::Generic,
        }
    }

    fn apply_fast_fusions(is_ref: &[bool], fast: &mut [FastOp], extra: &mut Vec<u32>) {
        let len = fast.len();
        let encode_init = |op: FastOp| -> Option<u32> {
            match op {
                FastOp::ConstInt { dst, val: 0 } => Some(u32::from(dst)),
                FastOp::MakeCaseEmpty { dst, tag: 0 } if !is_ref[usize::from(dst)] => {
                    Some((1u32 << 16) | u32::from(dst))
                }
                FastOp::ConstBool { dst, val: false } => Some((2u32 << 16) | u32::from(dst)),
                FastOp::ConstBool { dst, val: true } => Some((3u32 << 16) | u32::from(dst)),
                _ => None,
            }
        };
        let move_parts = |op: FastOp| -> Option<(u16, u16, u8)> {
            match op {
                FastOp::MoveInt { dst, src } => Some((dst, src, MoveKind::Int as u8)),
                FastOp::MoveVal { dst, src } => Some((dst, src, MoveKind::Val as u8)),
                FastOp::MoveRef { dst, src } => Some((dst, src, MoveKind::Ref as u8)),
                _ => None,
            }
        };
        let mut i = 0;
        while i < len {
            if encode_init(fast[i]).is_some() {
                let mut end = i + 1;
                while end < len && encode_init(fast[end]).is_some() && end - i < 32 {
                    end += 1;
                }
                if end - i >= 2
                    && end < len
                    && let FastOp::Jump { target_ip } = fast[end]
                {
                    let start = extra.len() as u32;
                    for &op in &fast[i..end] {
                        if let Some(word) = encode_init(op) {
                            extra.push(word);
                        }
                    }
                    fast[i] = FastOp::InitRunJump {
                        start,
                        count: (end - i) as u16,
                        target_ip,
                    };
                    i += 1;
                    continue;
                }
            }
            if let FastOp::Clear { .. } = fast[i] {
                let mut end = i + 1;
                while end < len && matches!(fast[end], FastOp::Clear { .. }) && end - i < 64 {
                    end += 1;
                }
                let run_len = end - i;
                if run_len >= 2 {
                    let start = extra.len() as u32;
                    let mut unique = 0u16;
                    for op in &fast[i..end] {
                        if let FastOp::Clear { reg } = *op {
                            let r = u32::from(reg);
                            if !extra[start as usize..].contains(&r) {
                                extra.push(r);
                                unique += 1;
                            }
                        }
                    }
                    if end < len
                        && let FastOp::Jump { target_ip } = fast[end]
                    {
                        fast[i] = FastOp::ClearRunJump {
                            start,
                            count: run_len as u16,
                            unique,
                            target_ip,
                        };
                    } else {
                        fast[i] = FastOp::ClearRun {
                            start,
                            count: run_len as u16,
                            unique,
                        };
                    }
                }
            }
            if i + 1 < len {
                match (fast[i], fast[i + 1]) {
                    (FastOp::LtInt { dst, a, b }, FastOp::Branch { cond, t_ip, f_ip })
                        if dst == cond =>
                    {
                        fast[i] = FastOp::CompareBranch {
                            cmp: CmpOp::Lt,
                            dst,
                            a,
                            b,
                            t_ip,
                            f_ip,
                        };
                    }
                    (FastOp::LeInt { dst, a, b }, FastOp::Branch { cond, t_ip, f_ip })
                        if dst == cond =>
                    {
                        fast[i] = FastOp::CompareBranch {
                            cmp: CmpOp::Le,
                            dst,
                            a,
                            b,
                            t_ip,
                            f_ip,
                        };
                    }
                    (FastOp::EqInt { dst, a, b }, FastOp::Branch { cond, t_ip, f_ip })
                        if dst == cond =>
                    {
                        fast[i] = FastOp::CompareBranch {
                            cmp: CmpOp::Eq,
                            dst,
                            a,
                            b,
                            t_ip,
                            f_ip,
                        };
                    }
                    (
                        FastOp::PrimListGet {
                            dst,
                            list,
                            idx,
                            result_ty,
                            shape,
                        },
                        FastOp::Switch {
                            scrut,
                            start,
                            count: 2,
                        },
                    ) if dst == scrut => {
                        let none_ip = extra[start as usize];
                        let some_ip = extra[start as usize + 1];
                        let unpack_dst = match fast.get(some_ip as usize) {
                            Some(&FastOp::CaseFieldInline {
                                dst: fd,
                                src,
                                kind: TypeKind::Int,
                            }) if src == dst && shape == CaseShape::Inline => Some((fd, false)),
                            Some(&FastOp::CaseFieldRef { dst: fd, src })
                                if src == dst && shape == CaseShape::Ref =>
                            {
                                Some((fd, true))
                            }
                            _ => None,
                        };
                        let extra_idx = extra.len() as u32;
                        extra.push(result_ty);
                        extra.push(none_ip);
                        extra.push(some_ip);
                        if let Some((field_dst, is_ref_field)) = unpack_dst {
                            extra.push(u32::from(field_dst));
                            extra.push(u32::from(is_ref_field));
                            fast[i] = FastOp::PrimListGetUnpack {
                                dst,
                                list,
                                idx,
                                extra_idx,
                                shape,
                            };
                        } else {
                            fast[i] = FastOp::PrimListGetBranch {
                                dst,
                                list,
                                idx,
                                extra_idx,
                                shape,
                            };
                        }
                    }
                    (
                        FastOp::PrimMapGet {
                            dst,
                            map,
                            key,
                            result_ty,
                            shape,
                        },
                        FastOp::Switch {
                            scrut,
                            start,
                            count: 2,
                        },
                    ) if dst == scrut => {
                        let none_ip = extra[start as usize];
                        let some_ip = extra[start as usize + 1];
                        let unpack_dst = match fast.get(some_ip as usize) {
                            Some(&FastOp::CaseFieldInline {
                                dst: fd,
                                src,
                                kind: TypeKind::Int,
                            }) if src == dst && shape == CaseShape::Inline => Some((fd, false)),
                            Some(&FastOp::CaseFieldRef { dst: fd, src })
                                if src == dst && shape == CaseShape::Ref =>
                            {
                                Some((fd, true))
                            }
                            _ => None,
                        };
                        let extra_idx = extra.len() as u32;
                        extra.push(result_ty);
                        extra.push(none_ip);
                        extra.push(some_ip);
                        if let Some((field_dst, is_ref_field)) = unpack_dst {
                            extra.push(u32::from(field_dst));
                            extra.push(u32::from(is_ref_field));
                            fast[i] = FastOp::PrimMapGetUnpack {
                                dst,
                                map,
                                key,
                                extra_idx,
                                shape,
                            };
                        } else {
                            fast[i] = FastOp::PrimMapGetBranch {
                                dst,
                                map,
                                key,
                                extra_idx,
                                shape,
                            };
                        }
                    }
                    (
                        FastOp::ConstInt {
                            dst: c_dst,
                            val: imm,
                        },
                        FastOp::AddInt { dst, a, b },
                    ) if b == c_dst && a != c_dst => {
                        fast[i] = FastOp::ConstAddInt {
                            c_dst,
                            dst,
                            lhs: a,
                            imm,
                        };
                    }
                    (
                        FastOp::ConstInt {
                            dst: c_dst,
                            val: imm,
                        },
                        FastOp::AddInt { dst, a, b },
                    ) if a == c_dst && b != c_dst => {
                        fast[i] = FastOp::ConstAddInt {
                            c_dst,
                            dst,
                            lhs: b,
                            imm,
                        };
                    }
                    (
                        FastOp::ConstInt {
                            dst: c_dst,
                            val: imm,
                        },
                        FastOp::RemInt { dst, a, b },
                    ) if b == c_dst && a != c_dst && imm != 0 => {
                        fast[i] = FastOp::ConstRemInt {
                            c_dst,
                            dst,
                            lhs: a,
                            imm,
                        };
                    }
                    (
                        FastOp::AddInt { dst, a, b },
                        FastOp::ConstInt {
                            dst: c_dst,
                            val: imm,
                        },
                    ) => {
                        fast[i] = FastOp::AddConst {
                            dst,
                            a,
                            b,
                            c_dst,
                            imm,
                        };
                    }
                    (
                        FastOp::ConstOther {
                            dst: dst0,
                            k,
                            dst_ref,
                        },
                        FastOp::Dup {
                            dst: dst1,
                            src,
                            dst_ref: dup_ref,
                        },
                    ) if src == dst0 && dst_ref == dup_ref => {
                        fast[i] = FastOp::ConstDup {
                            dst0,
                            dst1,
                            k,
                            dst_ref,
                        };
                    }
                    (op0, op1) => {
                        if let (Some((d0, s0, k0)), Some((d1, s1, k1))) =
                            (move_parts(op0), move_parts(op1))
                        {
                            let flags = k0 | (k1 << 2);
                            fast[i] = if i + 2 < len
                                && let FastOp::Jump { target_ip } = fast[i + 2]
                            {
                                FastOp::MovePairJump {
                                    d0,
                                    s0,
                                    d1,
                                    s1,
                                    flags,
                                    target_ip,
                                }
                            } else {
                                FastOp::MovePair {
                                    d0,
                                    s0,
                                    d1,
                                    s1,
                                    flags,
                                }
                            };
                        }
                    }
                }
            }
            i += 1;
        }
        let mut j = 0;
        while j < len {
            if let FastOp::MovePair {
                d0,
                s0,
                d1,
                s1,
                flags: f0,
            } = fast[j]
            {
                if j + 2 < len
                    && let FastOp::MovePairJump {
                        d0: d2,
                        s0: s2,
                        d1: d3,
                        s1: s3,
                        flags: f1,
                        target_ip,
                    } = fast[j + 2]
                {
                    let extra_idx = extra.len() as u32;
                    extra.push(u32::from(d0) | (u32::from(s0) << 16));
                    extra.push(u32::from(d1) | (u32::from(s1) << 16));
                    extra.push(u32::from(d2) | (u32::from(s2) << 16));
                    extra.push(u32::from(d3) | (u32::from(s3) << 16));
                    extra.push(u32::from(f0) | (u32::from(f1) << 8));
                    fast[j] = FastOp::MoveQuadJump {
                        extra_idx,
                        target_ip,
                    };
                } else if j + 2 < len
                    && let FastOp::ClearRun {
                        start: c0_start,
                        count: c0_count,
                        unique: c0_uniq,
                    } = fast[j + 2]
                {
                    let m1 = j + 2 + usize::from(c0_count);
                    if m1 + 2 < len
                        && let FastOp::MovePair {
                            d0: d2,
                            s0: s2,
                            d1: d3,
                            s1: s3,
                            flags: f1,
                        } = fast[m1]
                        && let FastOp::ClearRunJump {
                            start: c1_start,
                            count: c1_count,
                            unique: c1_uniq,
                            target_ip,
                        } = fast[m1 + 2]
                    {
                        let total_steps = 5u16.saturating_add(c0_count).saturating_add(c1_count);
                        let extra_idx = extra.len() as u32;
                        extra.push(u32::from(d0) | (u32::from(s0) << 16));
                        extra.push(u32::from(d1) | (u32::from(s1) << 16));
                        extra.push(u32::from(d2) | (u32::from(s2) << 16));
                        extra.push(u32::from(d3) | (u32::from(s3) << 16));
                        extra.push(u32::from(f0) | (u32::from(f1) << 8));
                        extra.push(c0_start);
                        extra.push(u32::from(c0_uniq));
                        extra.push(c1_start);
                        extra.push(u32::from(c1_uniq));
                        fast[j] = FastOp::LoopStepJump {
                            extra_idx,
                            steps: total_steps,
                            target_ip,
                        };
                    }
                }
            }
            j += 1;
        }
    }

    pub(crate) fn instruction(&self, pc: u32) -> DecodedInstruction {
        let index = self.by_pc[pc as usize] as usize;
        let inst = self.instructions[index];
        let meta = self.metadata[index];
        DecodedInstruction {
            op: inst.op,
            inline: meta.inline.then(|| inst.operands.map(u32::from)),
            fixed: usize::from(meta.fixed),
            variable: usize::from(meta.variable),
            next_pc: pc + 1 + u32::from(meta.fixed) + u32::from(meta.variable),
        }
    }
}
