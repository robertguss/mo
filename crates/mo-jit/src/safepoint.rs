#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use cranelift_codegen::ir::{Type, types};
use mo_bytecode::{
    BytecodeFile, FunctionDef, LoadError, OPCODE_MASK, OPCODE_VARIABLE_SHIFT, TypeKind,
};
use mo_def::limits::MO_LIMIT_FUNCTION_REGISTER_BLOCKS;
use mo_def::{Opcode, OperandAccess, OperandKind};

use crate::abi::ScalarKind;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scalar {
    Unit,
    Bits8,
    Bits32,
    Bits64,
    Float,
}

impl Scalar {
    pub(crate) fn for_type(file: &BytecodeFile, ty: u32) -> Option<Self> {
        let ty = file.types.get(ty);
        Some(match ty.kind {
            TypeKind::Unit => Self::Unit,
            TypeKind::Bool | TypeKind::Byte => Self::Bits8,
            TypeKind::Char => Self::Bits32,
            TypeKind::Int | TypeKind::Time | TypeKind::Duration => Self::Bits64,
            TypeKind::Float => Self::Float,
            TypeKind::Choice if !ty.is_reference && !ty.has_fields => Self::Bits32,
            _ => return None,
        })
    }

    pub(crate) fn kind_for_type(file: &BytecodeFile, ty: u32) -> Option<ScalarKind> {
        let ty = file.types.get(ty);
        Some(match ty.kind {
            TypeKind::Unit => ScalarKind::Unit,
            TypeKind::Bool => ScalarKind::Bool,
            TypeKind::Byte => ScalarKind::Byte,
            TypeKind::Char => ScalarKind::Char,
            TypeKind::Int => ScalarKind::Int,
            TypeKind::Float => ScalarKind::Float,
            TypeKind::Time => ScalarKind::Time,
            TypeKind::Duration => ScalarKind::Duration,
            TypeKind::Choice if !ty.is_reference && !ty.has_fields => ScalarKind::ChoiceTag,
            _ => return None,
        })
    }

    pub(crate) fn native_type(self) -> Option<Type> {
        match self {
            Self::Unit => None,
            Self::Bits8 => Some(types::I8),
            Self::Bits32 => Some(types::I32),
            Self::Bits64 => Some(types::I64),
            Self::Float => Some(types::F64),
        }
    }
}

pub(crate) struct Instruction<'a> {
    pub(crate) opcode: Opcode,
    pub(crate) operands: &'a [u32],
    pub(crate) next: u32,
}

pub(crate) fn instruction(def: &FunctionDef, pc: u32) -> Result<Instruction<'_>, LoadError> {
    let head = *def.code.get(pc as usize).ok_or_else(|| invalid(pc))?;
    let opcode = Opcode::from_u16((head & OPCODE_MASK) as u16).ok_or_else(|| invalid(pc))?;
    let count = u32::from(opcode.info().fixed_count) + (head >> OPCODE_VARIABLE_SHIFT);
    let next = pc + 1 + count;
    let operands = def
        .code
        .get(pc as usize + 1..next as usize)
        .ok_or_else(|| invalid(pc))?;
    Ok(Instruction {
        opcode,
        operands,
        next,
    })
}

pub(crate) fn invalid(pc: u32) -> LoadError {
    LoadError::invalid(pc, "invalid native instruction")
}

pub(crate) struct BasicBlock {
    pub(crate) entry_pc: u32,
    pub(crate) insts: Vec<u32>,
    pub(crate) dispatch: bool,
}

pub(crate) struct FunctionAnalysis {
    pub(crate) readable: BTreeMap<u32, Vec<usize>>,
    pub(crate) blocks: Vec<BasicBlock>,
}

pub(crate) fn analyze(
    file: &BytecodeFile,
    function: u32,
    scalars: &[Option<Scalar>],
) -> Result<FunctionAnalysis, LoadError> {
    let readable = readable_scalars(file, function, scalars)?;
    let def = &file.functions[function as usize];
    let blocks = basic_blocks(def, &readable)?;
    Ok(FunctionAnalysis { readable, blocks })
}

fn readable_scalars(
    file: &BytecodeFile,
    function: u32,
    scalars: &[Option<Scalar>],
) -> Result<BTreeMap<u32, Vec<usize>>, LoadError> {
    let def = &file.functions[function as usize];
    let mut scalar_to_reg = Vec::new();
    let mut reg_to_scalar = vec![u32::MAX; scalars.len()];
    for (r, &scalar) in scalars.iter().enumerate() {
        if scalar.is_some() {
            reg_to_scalar[r] = scalar_to_reg.len() as u32;
            scalar_to_reg.push(r);
        }
    }
    let words = scalar_to_reg.len().div_ceil(64);
    let mut pc_to_row = vec![u32::MAX; def.code.len()];
    let mut raw_pcs = Vec::new();
    let mut raw_bits = Vec::new();
    let mut work = 0usize;
    let result = mo_bytecode::verify::visit_readable(file, function, |pc, readable| {
        work += scalar_to_reg.len().max(1);
        if work > MO_LIMIT_FUNCTION_REGISTER_BLOCKS as usize {
            return false;
        }
        let pc_idx = pc as usize;
        let row = if pc_to_row[pc_idx] == u32::MAX {
            let next_row = raw_pcs.len();
            pc_to_row[pc_idx] = next_row as u32;
            raw_pcs.push(pc);
            raw_bits.resize((next_row + 1) * words, 0);
            next_row * words
        } else {
            let existing = (pc_to_row[pc_idx] as usize) * words;
            raw_bits[existing..existing + words].fill(0);
            existing
        };
        for (s_idx, &r) in scalar_to_reg.iter().enumerate() {
            if readable[r] {
                raw_bits[row + (s_idx >> 6)] |= 1u64 << (s_idx & 63);
            }
        }
        true
    });
    if work > MO_LIMIT_FUNCTION_REGISTER_BLOCKS as usize {
        return Err(LoadError::limit(
            0,
            "JIT scalar register analysis exceeds register-block limit",
        ));
    }
    result?;
    if words == 0 {
        return Ok(raw_pcs.into_iter().map(|pc| (pc, Vec::new())).collect());
    }
    let mut order: Vec<usize> = (0..raw_pcs.len()).collect();
    order.sort_unstable_by_key(|&idx| raw_pcs[idx]);
    let n = order.len();
    let mut pcs = Vec::with_capacity(n);
    let mut readable_bits = vec![0u64; n * words];
    pc_to_row.fill(u32::MAX);
    for (sorted_idx, &raw_idx) in order.iter().enumerate() {
        let pc = raw_pcs[raw_idx];
        pcs.push(pc);
        pc_to_row[pc as usize] = sorted_idx as u32;
        let src = raw_idx * words;
        let dst = sorted_idx * words;
        readable_bits[dst..dst + words].copy_from_slice(&raw_bits[src..src + words]);
    }
    live_scalars_bitset(
        file,
        function,
        &pcs,
        &pc_to_row,
        &reg_to_scalar,
        &scalar_to_reg,
        words,
        &readable_bits,
    )
}

fn ends_block(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::Jump
            | Opcode::Branch
            | Opcode::Switch
            | Opcode::Call
            | Opcode::TailCall
            | Opcode::CallClosure
            | Opcode::TailCallClosure
            | Opcode::Ret
            | Opcode::Stop
            | Opcode::Fail
            | Opcode::Host
            | Opcode::Sim
    )
}

fn basic_blocks(
    def: &FunctionDef,
    readable: &BTreeMap<u32, Vec<usize>>,
) -> Result<Vec<BasicBlock>, LoadError> {
    let mut leaders = BTreeSet::from([0u32]);
    let mut dispatch = BTreeSet::from([0u32]);
    for &pc in readable.keys() {
        let inst = instruction(def, pc)?;
        match inst.opcode {
            Opcode::Jump => {
                let target = inst.operands[0];
                leaders.insert(target);
                if target <= pc {
                    dispatch.insert(target);
                }
            }
            Opcode::Branch | Opcode::Switch => {
                for &target in &inst.operands[1..] {
                    leaders.insert(target);
                    if target <= pc {
                        dispatch.insert(target);
                    }
                }
            }
            _ => {}
        }
        if ends_block(inst.opcode) && readable.contains_key(&inst.next) {
            leaders.insert(inst.next);
            if matches!(
                inst.opcode,
                Opcode::Call | Opcode::CallClosure | Opcode::Host | Opcode::Sim
            ) {
                dispatch.insert(inst.next);
            }
        }
    }
    let pcs: Vec<u32> = readable.keys().copied().collect();
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < pcs.len() {
        let entry_pc = pcs[i];
        let mut insts = vec![entry_pc];
        i += 1;
        while i < pcs.len() && !leaders.contains(&pcs[i]) {
            insts.push(pcs[i]);
            i += 1;
        }
        blocks.push(BasicBlock {
            entry_pc,
            insts,
            dispatch: dispatch.contains(&entry_pc),
        });
    }
    Ok(blocks)
}

#[expect(
    clippy::too_many_arguments,
    reason = "bitset liveness takes precomputed pc table, scalar register maps, and flat readable bitset"
)]
fn live_scalars_bitset(
    file: &BytecodeFile,
    function: u32,
    pcs: &[u32],
    pc_to_idx: &[u32],
    reg_to_scalar: &[u32],
    scalar_to_reg: &[usize],
    words: usize,
    readable_bits: &[u64],
) -> Result<BTreeMap<u32, Vec<usize>>, LoadError> {
    let def = &file.functions[function as usize];
    let n = pcs.len();
    let scalar_debug: Vec<(u32, u32, usize)> = file.debug[function as usize]
        .names
        .iter()
        .filter_map(|name| {
            let s_idx = *reg_to_scalar.get(name.reg as usize)?;
            (s_idx != u32::MAX).then_some((name.code_start, name.code_end, s_idx as usize))
        })
        .collect();
    let mut use_bits = vec![0u64; n * words];
    let mut kill_bits = vec![0u64; n * words];
    let mut succs: Vec<Vec<usize>> = Vec::with_capacity(n);
    for (i, &pc) in pcs.iter().enumerate() {
        let base = i * words;
        let inst = instruction(def, pc)?;
        let info = inst.opcode.info();
        for (op_i, &operand) in inst.operands.iter().enumerate() {
            let arg = if op_i < usize::from(info.fixed_count) {
                info.fixed[op_i]
            } else {
                info.variable
            };
            if arg.kind != OperandKind::Register {
                continue;
            }
            let Some(&s_idx) = reg_to_scalar.get(operand as usize) else {
                continue;
            };
            if s_idx == u32::MAX {
                continue;
            }
            let s = s_idx as usize;
            let word = base + (s >> 6);
            let bit = 1u64 << (s & 63);
            match arg.access {
                OperandAccess::Write | OperandAccess::TokenWrite => kill_bits[word] |= bit,
                _ if readable_bits[word] & bit != 0 => use_bits[word] |= bit,
                _ => {}
            }
        }
        for &(start, end, s) in &scalar_debug {
            if start <= pc && pc < end {
                let word = base + (s >> 6);
                let bit = 1u64 << (s & 63);
                use_bits[word] |= readable_bits[word] & bit;
            }
        }
        let targets: &[u32] = match inst.opcode {
            Opcode::Jump => inst.operands,
            Opcode::Branch | Opcode::Switch => &inst.operands[1..],
            Opcode::Ret
            | Opcode::Stop
            | Opcode::Fail
            | Opcode::TailCall
            | Opcode::TailCallClosure => &[],
            _ => std::slice::from_ref(&inst.next),
        };
        let mut out = Vec::with_capacity(targets.len());
        for &t in targets {
            if let Some(&idx) = pc_to_idx.get(t as usize)
                && idx != u32::MAX
            {
                out.push(idx as usize);
            }
        }
        succs.push(out);
    }
    let live = solve_liveness_bitset(pcs, words, readable_bits, &use_bits, &kill_bits, &succs)?;
    Ok(decode_live_snapshots(pcs, words, &live, scalar_to_reg))
}

fn solve_liveness_bitset(
    pcs: &[u32],
    words: usize,
    readable_bits: &[u64],
    use_bits: &[u64],
    kill_bits: &[u64],
    succs: &[Vec<usize>],
) -> Result<Vec<u64>, LoadError> {
    let n = pcs.len();
    let mut live = vec![0u64; n * words];
    let mut next_row = vec![0u64; words];
    let mut work = 0usize;
    loop {
        let mut changed = false;
        for i in (0..n).rev() {
            let base = i * words;
            next_row.copy_from_slice(&use_bits[base..base + words]);
            for &s in &succs[i] {
                let s_base = s * words;
                for w in 0..words {
                    next_row[w] |= live[s_base + w] & !kill_bits[base + w];
                }
            }
            let mut count = 0usize;
            for w in 0..words {
                next_row[w] &= readable_bits[base + w];
                count += next_row[w].count_ones() as usize;
            }
            work += count.max(1);
            if work > MO_LIMIT_FUNCTION_REGISTER_BLOCKS as usize {
                return Err(LoadError::limit(
                    pcs[i],
                    "JIT liveness exceeds register-block limit",
                ));
            }
            let row_slice = &mut live[base..base + words];
            if row_slice != next_row.as_slice() {
                row_slice.copy_from_slice(&next_row);
                changed = true;
            }
        }
        if !changed {
            return Ok(live);
        }
    }
}

fn decode_live_snapshots(
    pcs: &[u32],
    words: usize,
    live: &[u64],
    scalar_to_reg: &[usize],
) -> BTreeMap<u32, Vec<usize>> {
    let mut snapshots = BTreeMap::new();
    for (i, &pc) in pcs.iter().enumerate() {
        let base = i * words;
        let mut regs = Vec::new();
        for w in 0..words {
            let mut bits = live[base + w];
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                regs.push(scalar_to_reg[(w << 6) + bit]);
                bits &= bits - 1;
            }
        }
        snapshots.insert(pc, regs);
    }
    snapshots
}
