#![forbid(unsafe_code)]

use mo_bytecode::{BytecodeFile, OPCODE_MASK, OPCODE_VARIABLE_SHIFT, TypeKind};
use mo_def::Opcode;

#[derive(Clone, Copy)]
struct DecodedInst {
    op: Opcode,
    operands: [u16; 3],
}

const _: () = assert!(size_of::<DecodedInst>() == 8);

#[derive(Clone, Copy)]
pub(crate) enum Fusion {
    CompareBranch,
    AddConst,
    MovePair,
}

#[derive(Clone, Copy)]
struct Metadata {
    pc: u32,
    fixed: u8,
    variable: u16,
    inline: bool,
    fusion: Option<Fusion>,
}

pub(crate) struct DecodedFunction {
    by_pc: Box<[u32]>,
    instructions: Box<[DecodedInst]>,
    metadata: Box<[Metadata]>,
}

pub(crate) struct DecodedInstruction {
    pub(crate) op: Opcode,
    pub(crate) inline: Option<[u32; 3]>,
    pub(crate) fixed: usize,
    pub(crate) variable: usize,
    pub(crate) next_pc: u32,
    pub(crate) fusion: Option<Fusion>,
}

impl DecodedFunction {
    pub(crate) fn build(file: &BytecodeFile) -> Vec<Self> {
        file.functions
            .iter()
            .map(|function| {
                let code = &function.code;
                let mut by_pc = vec![u32::MAX; code.len()];
                let mut pc = 0;
                let mut instructions = Vec::new();
                let mut metadata: Vec<Metadata> = Vec::new();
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
                    if let Some(prior) = metadata.last_mut() {
                        let previous = instructions.last().map(|inst: &DecodedInst| inst.op);
                        prior.fusion = match (previous, info.opcode) {
                            (
                                Some(Opcode::EqInt | Opcode::LtInt | Opcode::LeInt),
                                Opcode::Branch,
                            ) if code[prior.pc as usize + 1] == words[0] => {
                                Some(Fusion::CompareBranch)
                            }
                            (Some(Opcode::AddInt), Opcode::Const)
                                if file.types.get(file.constants[words[1] as usize].ty).kind
                                    == TypeKind::Int =>
                            {
                                Some(Fusion::AddConst)
                            }
                            (Some(Opcode::Move), Opcode::Move) => Some(Fusion::MovePair),
                            _ => None,
                        };
                    }
                    by_pc[pc] = instructions.len() as u32;
                    instructions.push(DecodedInst {
                        op: info.opcode,
                        operands,
                    });
                    metadata.push(Metadata {
                        pc: pc as u32,
                        fixed: info.fixed_count,
                        variable,
                        inline,
                        fusion: None,
                    });
                    pc += 1 + fixed + usize::from(variable);
                }
                Self {
                    by_pc: by_pc.into_boxed_slice(),
                    instructions: instructions.into_boxed_slice(),
                    metadata: metadata.into_boxed_slice(),
                }
            })
            .collect()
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
            fusion: meta.fusion,
        }
    }
}
