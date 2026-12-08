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
    let registers: Vec<_> = scalars
        .iter()
        .enumerate()
        .filter_map(|(r, &scalar)| scalar.map(|_| r))
        .collect();
    let mut snapshots = BTreeMap::new();
    let mut work = 0usize;
    let result = mo_bytecode::verify::visit_readable(file, function, |pc, readable| {
        work += registers.len().max(1);
        if work > MO_LIMIT_FUNCTION_REGISTER_BLOCKS as usize {
            return false;
        }
        snapshots.insert(
            pc,
            registers.iter().copied().filter(|&r| readable[r]).collect(),
        );
        true
    });
    if work > MO_LIMIT_FUNCTION_REGISTER_BLOCKS as usize {
        return Err(LoadError::limit(
            0,
            "JIT scalar register analysis exceeds register-block limit",
        ));
    }
    result?;
    live_scalars(file, function, &mut snapshots)?;
    Ok(snapshots)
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

struct Flow<'a> {
    successors: &'a [u32],
    uses: Vec<usize>,
    written: Option<usize>,
}

fn scalar_flow<'a>(inst: &'a Instruction<'a>, readable: &[usize]) -> Flow<'a> {
    let info = inst.opcode.info();
    let mut uses = Vec::new();
    let mut written = None;
    for (i, &operand) in inst.operands.iter().enumerate() {
        let register = operand as usize;
        let arg = if i < usize::from(info.fixed_count) {
            info.fixed[i]
        } else {
            info.variable
        };
        if arg.kind != OperandKind::Register {
            continue;
        }
        match arg.access {
            OperandAccess::Write | OperandAccess::TokenWrite => written = Some(register),
            _ if readable.binary_search(&register).is_ok() => uses.push(register),
            _ => {}
        }
    }
    let successors = match inst.opcode {
        Opcode::Jump => inst.operands,
        Opcode::Branch | Opcode::Switch => &inst.operands[1..],
        Opcode::Ret | Opcode::Stop | Opcode::Fail | Opcode::TailCall | Opcode::TailCallClosure => {
            &[]
        }
        _ => std::slice::from_ref(&inst.next),
    };
    Flow {
        successors,
        uses,
        written,
    }
}

fn live_scalars(
    file: &BytecodeFile,
    function: u32,
    snapshots: &mut BTreeMap<u32, Vec<usize>>,
) -> Result<(), LoadError> {
    let def = &file.functions[function as usize];
    if def.register_types.len() <= 64 {
        return live_scalars_u64(file, function, snapshots);
    }
    let debug = &file.debug[function as usize].names;
    let instructions = snapshots
        .keys()
        .map(|&pc| Ok((pc, instruction(def, pc)?)))
        .collect::<Result<BTreeMap<_, _>, LoadError>>()?;
    let flow: BTreeMap<_, _> = instructions
        .iter()
        .map(|(&pc, inst)| {
            let regs = &snapshots[&pc];
            let mut flow = scalar_flow(inst, regs);
            flow.uses.extend(debug.iter().filter_map(|name| {
                let reg = name.reg as usize;
                (name.code_start <= pc && pc < name.code_end && regs.binary_search(&reg).is_ok())
                    .then_some(reg)
            }));
            (pc, flow)
        })
        .collect();
    let mut live: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    let mut work = 0usize;
    loop {
        let mut changed = false;
        for (&pc, flow) in flow.iter().rev() {
            let mut regs = flow.uses.clone();
            for successor in flow.successors {
                if let Some(needed) = live.get(successor) {
                    regs.extend(
                        needed
                            .iter()
                            .copied()
                            .filter(|reg| Some(*reg) != flow.written),
                    );
                }
            }
            work += regs.len().max(1);
            if work > MO_LIMIT_FUNCTION_REGISTER_BLOCKS as usize {
                return Err(LoadError::limit(
                    pc,
                    "JIT liveness exceeds register-block limit",
                ));
            }
            regs.sort_unstable();
            regs.dedup();
            regs.retain(|reg| snapshots[&pc].binary_search(reg).is_ok());
            if live.get(&pc) != Some(&regs) {
                live.insert(pc, regs);
                changed = true;
            }
        }
        if !changed {
            *snapshots = live;
            return Ok(());
        }
    }
}

fn live_scalars_u64(
    file: &BytecodeFile,
    function: u32,
    snapshots: &mut BTreeMap<u32, Vec<usize>>,
) -> Result<(), LoadError> {
    let def = &file.functions[function as usize];
    let debug = &file.debug[function as usize].names;
    let pcs: Vec<u32> = snapshots.keys().copied().collect();
    let n = pcs.len();
    let mut readable_mask = vec![0u64; n];
    let mut use_mask = vec![0u64; n];
    let mut kill_mask = vec![0u64; n];
    let mut succs: Vec<Vec<usize>> = Vec::with_capacity(n);
    for (i, &pc) in pcs.iter().enumerate() {
        let mut rmask = 0u64;
        for &r in &snapshots[&pc] {
            rmask |= 1u64 << r;
        }
        readable_mask[i] = rmask;
        let inst = instruction(def, pc)?;
        let info = inst.opcode.info();
        let mut umask = 0u64;
        let mut kmask = 0u64;
        for (op_i, &operand) in inst.operands.iter().enumerate() {
            let arg = if op_i < usize::from(info.fixed_count) {
                info.fixed[op_i]
            } else {
                info.variable
            };
            if arg.kind != OperandKind::Register {
                continue;
            }
            let bit = 1u64 << (operand as usize);
            match arg.access {
                OperandAccess::Write | OperandAccess::TokenWrite => kmask |= bit,
                _ if rmask & bit != 0 => umask |= bit,
                _ => {}
            }
        }
        for name in debug {
            if name.code_start <= pc && pc < name.code_end {
                umask |= rmask & (1u64 << (name.reg as usize));
            }
        }
        use_mask[i] = umask;
        kill_mask[i] = kmask;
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
            if let Ok(idx) = pcs.binary_search(&t) {
                out.push(idx);
            }
        }
        succs.push(out);
    }
    let mut live = vec![0u64; n];
    let mut work = 0usize;
    loop {
        let mut changed = false;
        for i in (0..n).rev() {
            let mut next = use_mask[i];
            let keep = !kill_mask[i];
            for &s in &succs[i] {
                next |= live[s] & keep;
            }
            next &= readable_mask[i];
            work += (next.count_ones() as usize).max(1);
            if work > MO_LIMIT_FUNCTION_REGISTER_BLOCKS as usize {
                return Err(LoadError::limit(
                    pcs[i],
                    "JIT liveness exceeds register-block limit",
                ));
            }
            if live[i] != next {
                live[i] = next;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for (i, &pc) in pcs.iter().enumerate() {
        let mut bits = live[i];
        let regs = snapshots.get_mut(&pc).unwrap_or_else(|| unreachable!());
        regs.clear();
        while bits != 0 {
            let r = bits.trailing_zeros() as usize;
            regs.push(r);
            bits &= bits - 1;
        }
    }
    Ok(())
}
