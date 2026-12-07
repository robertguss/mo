#![forbid(unsafe_code)]

use cranelift_codegen::ir::{Type, types};
use mo_bytecode::{
    BytecodeFile, FunctionDef, LoadError, OPCODE_MASK, OPCODE_VARIABLE_SHIFT, TypeKind,
};
use mo_def::Opcode;
use mo_def::limits::MO_LIMIT_FUNCTION_REGISTER_BLOCKS;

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
) -> Result<std::collections::BTreeMap<u32, Vec<usize>>, LoadError> {
    let registers: Vec<_> = scalars
        .iter()
        .enumerate()
        .filter_map(|(r, &scalar)| scalar.map(|_| r))
        .collect();
    let mut snapshots = std::collections::BTreeMap::new();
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
    Ok(snapshots)
}
