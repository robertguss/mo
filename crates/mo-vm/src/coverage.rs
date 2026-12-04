use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use mo_bytecode::BytecodeFile;

#[derive(Clone, Debug)]
pub struct CoverageCollector(Arc<Mutex<Vec<FunctionCoverage>>>);

#[derive(Clone, Debug)]
pub struct FunctionCoverage {
    instructions: Vec<u64>,
    branches: BTreeMap<u32, Vec<u64>>,
}

impl CoverageCollector {
    pub fn new(file: &BytecodeFile) -> Self {
        let functions = file
            .functions
            .iter()
            .map(|function| FunctionCoverage {
                instructions: vec![0; function.code.len().div_ceil(64)],
                branches: BTreeMap::new(),
            })
            .collect();
        Self(Arc::new(Mutex::new(functions)))
    }

    pub fn snapshot(&self) -> Vec<FunctionCoverage> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn instruction(&self, function: u32, pc: u32) {
        let mut functions = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let pc = pc as usize;
        functions[function as usize].instructions[pc / 64] |= 1 << (pc % 64);
    }

    pub(crate) fn branch(&self, function: u32, pc: u32, arm: usize, arms: usize) {
        let mut functions = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let words = functions[function as usize]
            .branches
            .entry(pc)
            .or_insert_with(|| vec![0; arms.div_ceil(64)]);
        words[arm / 64] |= 1 << (arm % 64);
    }
}

impl FunctionCoverage {
    pub fn executed(&self, pc: u32) -> bool {
        let pc = pc as usize;
        self.instructions
            .get(pc / 64)
            .is_some_and(|word| word & (1 << (pc % 64)) != 0)
    }

    pub fn taken(&self, pc: u32, arm: usize) -> bool {
        self.branches
            .get(&pc)
            .and_then(|words| words.get(arm / 64))
            .is_some_and(|word| word & (1 << (arm % 64)) != 0)
    }
}
