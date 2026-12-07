#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use cranelift_codegen::ir::{Type, types};
use mo_bytecode::{
    BytecodeFile, FunctionDef, LoadError, OPCODE_MASK, OPCODE_VARIABLE_SHIFT, TypeKind,
};
use mo_def::limits::MO_LIMIT_FUNCTION_REGISTER_BLOCKS;
use mo_def::{Opcode, OperandAccess, OperandKind};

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

pub(crate) fn readable_scalars(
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

pub(crate) struct Run {
    pub(crate) cost: i64,
    pub(crate) leader: bool,
}

pub(crate) fn runs(
    def: &FunctionDef,
    readable: &BTreeMap<u32, Vec<usize>>,
) -> Result<BTreeMap<u32, Run>, LoadError> {
    let mut leaders = BTreeSet::from([0]);
    for &pc in readable.keys() {
        let inst = instruction(def, pc)?;
        match inst.opcode {
            Opcode::Jump => leaders.extend(inst.operands),
            Opcode::Branch | Opcode::Switch => leaders.extend(&inst.operands[1..]),
            _ => {}
        }
        if matches!(
            inst.opcode,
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
                | Opcode::Prim
        ) {
            leaders.insert(inst.next);
        }
    }
    let mut cost = 0;
    let mut runs = BTreeMap::new();
    for &pc in readable.keys().rev() {
        cost += 1;
        let leader = leaders.contains(&pc);
        runs.insert(pc, Run { cost, leader });
        if leader {
            cost = 0;
        }
    }
    Ok(runs)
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
