#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::{AbiParam, Signature, UserFuncName, types};
use cranelift_codegen::isa::{OwnedTargetIsa, TargetIsa};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_jit::{JITBuilder, JITMemoryProvider, JITModule};
use cranelift_module::{FuncId, Linkage, Module, ModuleError, ModuleReloc};
use mo_bytecode::{BytecodeFile, ConstantValue, FunctionKind, LoadError, VerifiedBytecode};
use mo_def::Opcode;
use mo_def::limits::{
    MO_LIMIT_FUNCTION_REGISTER_BLOCKS, MO_LIMIT_JIT_CALL_THRESHOLD, MO_LIMIT_JIT_CODE_BYTES,
    MO_LIMIT_JIT_FUNCTIONS, MO_LIMIT_JIT_LOOP_THRESHOLD,
};

use crate::safepoint::{self, Scalar};
use crate::{Executable, JitExit, JitHelperTable, call_entry, lower};

const UNCOMPILED: usize = 0;
const NOT_COMPILABLE: usize = 1;

#[derive(Debug, thiserror::Error)]
pub enum JitError {
    #[error("native execution is unavailable for this target")]
    UnsupportedTarget,
    #[error("JIT function count exceeds {MO_LIMIT_JIT_FUNCTIONS}: {0}")]
    TooManyFunctions(usize),
    #[error("JIT code exceeds {MO_LIMIT_JIT_CODE_BYTES} bytes: {0}")]
    CodeBudgetExceeded(usize),
    #[error("cannot lower verified bytecode: {0}")]
    Lowering(#[from] LoadError),
    #[error("Cranelift failed: {0}")]
    Module(#[source] Box<ModuleError>),
    #[error("JIT compiler panicked: {0}")]
    Panicked(String),
}

fn panic_payload_text(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

impl From<ModuleError> for JitError {
    fn from(error: ModuleError) -> Self {
        Self::Module(Box::new(error))
    }
}

#[must_use]
pub const fn host_supports_jit() -> bool {
    cfg!(all(
        target_pointer_width = "64",
        any(target_arch = "x86_64", target_arch = "aarch64"),
        any(unix, windows)
    ))
}

struct CompiledEntry {
    fn_idx: usize,
    std_ptr: usize,
    fast_ptr: Option<usize>,
}

struct LazyCompilerState {
    fast_eligible: Option<Vec<bool>>,
    fast_ptrs: Vec<usize>,
    exhausted: bool,
}

pub struct CompiledJitImage {
    memory: Executable,
    file: Option<VerifiedBytecode>,
    code_ptrs: Box<[AtomicUsize]>,
    hot_counts: Box<[AtomicU32]>,
    code_bytes: AtomicUsize,
    compiled_functions: AtomicUsize,
    compiler: Mutex<LazyCompilerState>,
}

impl CompiledJitImage {
    pub fn compile(file: &VerifiedBytecode) -> Result<Self, JitError> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Self::compile_inner(file)))
            .unwrap_or_else(|payload| Err(JitError::Panicked(panic_payload_text(payload))))
    }

    fn compile_inner(file: &VerifiedBytecode) -> Result<Self, JitError> {
        if !host_supports_jit() {
            return Err(JitError::UnsupportedTarget);
        }
        let reachable = reachable_functions(file)?;
        let worth = worth_compiling(file, &reachable)?;
        let compiled_functions = worth.iter().filter(|&&w| w).count();
        if compiled_functions > MO_LIMIT_JIT_FUNCTIONS as usize {
            return Err(JitError::TooManyFunctions(compiled_functions));
        }
        let memory = Executable::new();
        if compiled_functions == 0 {
            return Ok(Self {
                memory,
                file: None,
                code_ptrs: Box::new([]),
                hot_counts: Box::new([]),
                code_bytes: AtomicUsize::new(0),
                compiled_functions: AtomicUsize::new(0),
                compiler: Mutex::new(LazyCompilerState {
                    fast_eligible: None,
                    fast_ptrs: Vec::new(),
                    exhausted: true,
                }),
            });
        }

        let fast = fast_call_eligible(file, &worth)?;
        let mut module = create_module(memory.memory_handle(), &[])?;
        let (ptrs, raw_bytes) = compile_functions(file, &mut module, &worth, &fast)?;
        drop(module);
        let code_bytes = raw_bytes.max(memory.allocated_bytes());
        if code_bytes > MO_LIMIT_JIT_CODE_BYTES as usize {
            return Err(JitError::CodeBudgetExceeded(code_bytes));
        }
        let code_ptrs = ptrs
            .into_iter()
            .map(|addr| AtomicUsize::new(if addr == 0 { NOT_COMPILABLE } else { addr }))
            .collect();
        Ok(Self {
            memory,
            file: None,
            code_ptrs,
            hot_counts: Box::new([]),
            code_bytes: AtomicUsize::new(code_bytes),
            compiled_functions: AtomicUsize::new(compiled_functions),
            compiler: Mutex::new(LazyCompilerState {
                fast_eligible: None,
                fast_ptrs: Vec::new(),
                exhausted: true,
            }),
        })
    }

    pub fn new_lazy(file: VerifiedBytecode) -> Result<Self, JitError> {
        if !host_supports_jit() {
            return Err(JitError::UnsupportedTarget);
        }
        let n = file.functions.len();
        let code_ptrs: Box<[AtomicUsize]> = file
            .functions
            .iter()
            .map(|def| {
                let within_lazy_budget = def.code.len().saturating_mul(def.register_types.len())
                    <= MO_LIMIT_FUNCTION_REGISTER_BLOCKS as usize;
                let initial = if eligible(def.kind) && !def.spec_code && within_lazy_budget {
                    UNCOMPILED
                } else {
                    NOT_COMPILABLE
                };
                AtomicUsize::new(initial)
            })
            .collect();
        let hot_counts: Box<[AtomicU32]> = (0..n).map(|_| AtomicU32::new(0)).collect();
        Ok(Self {
            memory: Executable::new(),
            file: Some(file),
            code_ptrs,
            hot_counts,
            code_bytes: AtomicUsize::new(0),
            compiled_functions: AtomicUsize::new(0),
            compiler: Mutex::new(LazyCompilerState {
                fast_eligible: None,
                fast_ptrs: vec![0; n],
                exhausted: false,
            }),
        })
    }

    #[must_use]
    pub const fn is_lazy(&self) -> bool {
        self.file.is_some()
    }

    #[must_use]
    pub fn code_bytes(&self) -> usize {
        self.code_bytes.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn compiled_functions(&self) -> usize {
        self.compiled_functions.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn can_enter(&self, function: u32) -> bool {
        self.address(function).is_some()
    }

    #[inline]
    pub fn record_call(&self, function: u32) -> bool {
        let Some(slot) = self.code_ptrs.get(function as usize) else {
            return false;
        };
        match slot.load(Ordering::Acquire) {
            UNCOMPILED => {
                let prev = self.hot_counts[function as usize].fetch_add(1, Ordering::Relaxed);
                if prev.saturating_add(1) >= MO_LIMIT_JIT_CALL_THRESHOLD as u32 {
                    self.compile_hot(function)
                } else {
                    false
                }
            }
            NOT_COMPILABLE => false,
            _ => true,
        }
    }

    #[inline]
    pub fn record_backedge(&self, function: u32) -> bool {
        let Some(slot) = self.code_ptrs.get(function as usize) else {
            return false;
        };
        match slot.load(Ordering::Acquire) {
            UNCOMPILED => {
                let prev = self.hot_counts[function as usize].fetch_add(1, Ordering::Relaxed);
                if prev.saturating_add(1) >= MO_LIMIT_JIT_LOOP_THRESHOLD as u32 {
                    self.compile_hot(function)
                } else {
                    false
                }
            }
            NOT_COMPILABLE => false,
            _ => true,
        }
    }

    pub fn compile_hot(&self, function: u32) -> bool {
        let idx = function as usize;
        let Some(file) = self.file.as_ref() else {
            return self.can_enter(function);
        };
        if idx >= self.code_ptrs.len() {
            return false;
        }
        let mut state = self.compiler.lock().unwrap_or_else(PoisonError::into_inner);
        match self.code_ptrs[idx].load(Ordering::Acquire) {
            UNCOMPILED => {}
            NOT_COMPILABLE => return false,
            _ => return true,
        }
        if state.exhausted {
            self.code_ptrs[idx].store(NOT_COMPILABLE, Ordering::Release);
            return false;
        }
        if state.fast_eligible.is_none() {
            let all_eligible: Vec<bool> = file
                .functions
                .iter()
                .map(|def| eligible(def.kind) && !def.spec_code)
                .collect();
            let fast_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                fast_call_eligible(file, &all_eligible)
            }));
            match fast_res {
                Ok(Ok(fast)) => state.fast_eligible = Some(fast),
                Ok(Err(_)) | Err(_) => {
                    state.exhausted = true;
                    self.code_ptrs[idx].store(NOT_COMPILABLE, Ordering::Release);
                    return false;
                }
            }
        }
        let Some(fast_eligible) = state.fast_eligible.as_deref() else {
            return false;
        };
        let compiled_so_far = self.compiled_functions.load(Ordering::Relaxed);
        let max_batch = (MO_LIMIT_JIT_FUNCTIONS as usize).saturating_sub(compiled_so_far);
        let batch = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            collect_lazy_batch(file, idx, fast_eligible, &self.code_ptrs, max_batch)
        })) {
            Ok(Ok(batch)) => batch,
            Ok(Err(JitError::TooManyFunctions(_))) | Err(_) => {
                state.exhausted = true;
                self.code_ptrs[idx].store(NOT_COMPILABLE, Ordering::Release);
                return false;
            }
            Ok(Err(_)) => {
                self.code_ptrs[idx].store(NOT_COMPILABLE, Ordering::Release);
                return false;
            }
        };
        let existing_bytes = self
            .code_bytes
            .load(Ordering::Relaxed)
            .max(self.memory.allocated_bytes());
        let compile_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            compile_lazy_batch(
                file,
                &self.memory,
                &batch,
                fast_eligible,
                &self.code_ptrs,
                &state.fast_ptrs,
                existing_bytes,
            )
        }));
        match compile_res {
            Ok(Ok((entries, new_total_bytes))) => {
                for entry in entries {
                    if let Some(fp) = entry.fast_ptr {
                        state.fast_ptrs[entry.fn_idx] = fp;
                    }
                    self.code_ptrs[entry.fn_idx].store(entry.std_ptr, Ordering::Release);
                }
                let tracked = new_total_bytes.max(self.memory.allocated_bytes());
                self.code_bytes.store(tracked, Ordering::Relaxed);
                self.compiled_functions
                    .fetch_add(batch.len(), Ordering::Relaxed);
                self.can_enter(function)
            }
            Ok(Err(JitError::CodeBudgetExceeded(_) | JitError::TooManyFunctions(_))) | Err(_) => {
                self.code_bytes
                    .store(self.memory.allocated_bytes(), Ordering::Relaxed);
                state.exhausted = true;
                for &fn_idx in &batch {
                    self.code_ptrs[fn_idx].store(NOT_COMPILABLE, Ordering::Release);
                }
                false
            }
            Ok(Err(_)) => {
                let tracked = self.memory.allocated_bytes();
                self.code_bytes.store(tracked, Ordering::Relaxed);
                if tracked >= MO_LIMIT_JIT_CODE_BYTES as usize {
                    state.exhausted = true;
                }
                for &fn_idx in &batch {
                    self.code_ptrs[fn_idx].store(NOT_COMPILABLE, Ordering::Release);
                }
                false
            }
        }
    }

    pub fn enter<C>(
        &self,
        function: u32,
        entry_pc: u32,
        ctx: &mut C,
        helpers: &JitHelperTable<C>,
        budget: i64,
    ) -> JitExit {
        let Some(address) = self.address(function) else {
            return JitExit::Interpret;
        };
        JitExit::decode(call_entry(address, ctx, helpers, entry_pc, budget))
    }

    fn address(&self, function: u32) -> Option<usize> {
        self.code_ptrs
            .get(function as usize)
            .map(|slot| slot.load(Ordering::Acquire))
            .filter(|&address| address > NOT_COMPILABLE)
    }
}

fn eligible(kind: FunctionKind) -> bool {
    matches!(kind, FunctionKind::Function | FunctionKind::Closure)
}

fn reachable_functions(file: &BytecodeFile) -> Result<Vec<bool>, LoadError> {
    let mut is_reachable = vec![false; file.functions.len()];
    let mut pending = Vec::new();
    for (i, def) in file.functions.iter().enumerate() {
        if def.module == 0 && eligible(def.kind) && !def.spec_code {
            is_reachable[i] = true;
            pending.push(i);
        }
    }
    for service in &file.services {
        let tools = service.tools.iter().map(|tool| tool.function);
        let timers = service
            .timers
            .iter()
            .flat_map(|timer| [timer.function, timer.interval]);
        for root in tools.chain(timers).chain(std::iter::once(service.start)) {
            mark_reachable(file, root, &mut is_reachable, &mut pending);
        }
    }
    for &init in &file.init {
        let Some(def) = file.functions.get(init as usize) else {
            return Err(safepoint::invalid(init));
        };
        let mut pc = 0;
        while (pc as usize) < def.code.len() {
            let inst = safepoint::instruction(def, pc)?;
            if matches!(inst.opcode, Opcode::Const | Opcode::MakeClosure)
                && let Some(target) = referenced_function(file, &inst)
            {
                mark_reachable(file, target, &mut is_reachable, &mut pending);
            }
            pc = inst.next;
        }
    }
    while let Some(i) = pending.pop() {
        let def = &file.functions[i];
        let mut pc = 0;
        while (pc as usize) < def.code.len() {
            let inst = safepoint::instruction(def, pc)?;
            if let Some(target) = referenced_function(file, &inst) {
                mark_reachable(file, target, &mut is_reachable, &mut pending);
            }
            pc = inst.next;
        }
    }
    Ok(is_reachable)
}

fn worth_compiling(file: &BytecodeFile, reachable: &[bool]) -> Result<Vec<bool>, LoadError> {
    let n = file.functions.len();
    let mut worth = vec![false; n];
    let mut any_worth = false;
    for (i, &is_reach) in reachable.iter().enumerate() {
        if !is_reach {
            continue;
        }
        let def = &file.functions[i];
        let mut pc = 0;
        let mut local = has_cfg_cycle(def)?;
        while !local && (pc as usize) < def.code.len() {
            let inst = safepoint::instruction(def, pc)?;
            let a = inst.operands;
            match inst.opcode {
                Opcode::Branch
                | Opcode::TailCall
                | Opcode::Reset
                | Opcode::Reuse
                | Opcode::SetField => local = true,
                Opcode::Call if a[1] as usize == i => local = true,
                op if is_scalar_compute_opcode(op) => local = true,
                _ => {}
            }
            pc = inst.next;
        }
        if local {
            worth[i] = true;
            any_worth = true;
        }
    }
    if !any_worth {
        return Ok(worth);
    }
    let mut callers: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, &is_reach) in reachable.iter().enumerate() {
        if !is_reach || worth[i] {
            continue;
        }
        let def = &file.functions[i];
        if !def
            .register_types
            .iter()
            .all(|&ty| Scalar::for_type(file, ty).is_some())
        {
            continue;
        }
        let mut pc = 0;
        while (pc as usize) < def.code.len() {
            let inst = safepoint::instruction(def, pc)?;
            if inst.opcode == Opcode::Call {
                let callee = inst.operands[1] as usize;
                if callee < n && reachable[callee] {
                    callers[callee].push(i);
                }
            }
            pc = inst.next;
        }
    }
    let mut pending: Vec<usize> = worth
        .iter()
        .enumerate()
        .filter_map(|(i, &w)| w.then_some(i))
        .collect();
    while let Some(callee) = pending.pop() {
        for &caller in &callers[callee] {
            if !worth[caller] {
                worth[caller] = true;
                pending.push(caller);
            }
        }
    }
    Ok(worth)
}

fn has_cfg_cycle(def: &mo_bytecode::FunctionDef) -> Result<bool, LoadError> {
    if def.code.is_empty() {
        return Ok(false);
    }
    let mut has_back_edge = false;
    let mut pc = 0u32;
    while (pc as usize) < def.code.len() {
        let inst = safepoint::instruction(def, pc)?;
        match inst.opcode {
            Opcode::Jump if inst.operands[0] <= pc => {
                has_back_edge = true;
                break;
            }
            Opcode::Branch | Opcode::Switch if inst.operands[1..].iter().any(|&t| t <= pc) => {
                has_back_edge = true;
                break;
            }
            _ => {}
        }
        pc = inst.next;
    }
    if !has_back_edge {
        return Ok(false);
    }
    let mut pcs = Vec::new();
    let mut insts = Vec::new();
    let mut pc = 0u32;
    while (pc as usize) < def.code.len() {
        let inst = safepoint::instruction(def, pc)?;
        pcs.push(pc);
        pc = inst.next;
        insts.push(inst);
    }
    let mut state = vec![0u8; pcs.len()];
    let mut stack = vec![(0usize, 0usize)];
    state[0] = 1;
    while let Some((node, edge)) = stack.pop() {
        let inst = &insts[node];
        let next_pc = match inst.opcode {
            Opcode::Jump => (edge == 0).then(|| inst.operands[0]),
            Opcode::Branch | Opcode::Switch => inst.operands.get(1 + edge).copied(),
            Opcode::Ret
            | Opcode::Stop
            | Opcode::Fail
            | Opcode::TailCall
            | Opcode::TailCallClosure => None,
            _ => (edge == 0 && (inst.next as usize) < def.code.len()).then_some(inst.next),
        };
        let Some(target_pc) = next_pc else {
            state[node] = 2;
            continue;
        };
        stack.push((node, edge + 1));
        if let Ok(target_idx) = pcs.binary_search(&target_pc) {
            if state[target_idx] == 1 {
                return Ok(true);
            }
            if state[target_idx] == 0 {
                state[target_idx] = 1;
                stack.push((target_idx, 0));
            }
        }
    }
    Ok(false)
}

fn is_scalar_compute_opcode(op: Opcode) -> bool {
    use Opcode::*;
    matches!(
        op,
        NegInt
            | NegFloat
            | NegDuration
            | Not
            | AddInt
            | SubInt
            | MulInt
            | DivInt
            | RemInt
            | AddFloat
            | SubFloat
            | MulFloat
            | DivFloat
            | RemFloat
            | AddDuration
            | SubDuration
            | ScaleDuration
            | AddTime
            | SubTime
            | DiffTime
            | EqInt
            | EqFloat
            | EqBool
            | EqByte
            | EqChar
            | EqTime
            | EqDuration
            | EqChoice
            | LtInt
            | LtFloat
            | LtBool
            | LtByte
            | LtChar
            | LtTime
            | LtDuration
            | LtChoice
            | LeInt
            | LeFloat
            | LeBool
            | LeByte
            | LeChar
            | LeTime
            | LeDuration
            | LeChoice
            | CmpFloat
    )
}

pub(crate) fn fast_call_eligible(
    file: &BytecodeFile,
    worth: &[bool],
) -> Result<Vec<bool>, LoadError> {
    let n = file.functions.len();
    let mut fast = vec![false; n];
    let mut call_edges: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, &is_worth) in worth.iter().enumerate() {
        if !is_worth {
            continue;
        }
        let def = &file.functions[i];
        if def.kind != FunctionKind::Function
            || !def.capture_types.is_empty()
            || def.parameters.len() > 6
            || def.register_types.len() > 64
            || Scalar::for_type(file, def.result_type).is_none()
        {
            continue;
        }
        if !def
            .register_types
            .iter()
            .all(|&ty| Scalar::for_type(file, ty).is_some())
        {
            continue;
        }
        let mut ok = true;
        let mut pc = 0;
        while (pc as usize) < def.code.len() {
            let inst = safepoint::instruction(def, pc)?;
            let a = inst.operands;
            match inst.opcode {
                Opcode::Jump | Opcode::Branch | Opcode::Switch | Opcode::Ret => {}
                Opcode::Move | Opcode::Dup | Opcode::Drop | Opcode::Clear => {}
                Opcode::Const => {
                    let is_imm = file
                        .constants
                        .get(a[1] as usize)
                        .is_some_and(|c| matches!(c.value, ConstantValue::Immediate64(_)));
                    if !is_imm {
                        ok = false;
                        break;
                    }
                }
                Opcode::MakeCase if a.len() == 3 => {}
                Opcode::TailCall if a[0] as usize == i => {}
                Opcode::Call => {
                    let callee = a[1] as usize;
                    if callee >= n {
                        ok = false;
                        break;
                    }
                    call_edges[i].push(callee);
                }
                op if is_scalar_compute_opcode(op) => {}
                _ => {
                    ok = false;
                    break;
                }
            }
            pc = inst.next;
        }
        fast[i] = ok;
    }
    let mut callers: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (caller, callees) in call_edges.iter().enumerate() {
        for &callee in callees {
            callers[callee].push(caller);
        }
    }
    let mut queue: Vec<usize> = (0..n).filter(|&i| !fast[i]).collect();
    while let Some(bad) = queue.pop() {
        for &caller in &callers[bad] {
            if fast[caller] {
                fast[caller] = false;
                queue.push(caller);
            }
        }
    }
    Ok(fast)
}

pub(crate) fn fast_call_signature(
    file: &BytecodeFile,
    function: u32,
    module: &JITModule,
) -> Signature {
    let mut sig = module.make_signature();
    let pointer = module.target_config().pointer_type();
    sig.params
        .extend([pointer, pointer, types::I64, types::I64, types::I64].map(AbiParam::new));
    let def = &file.functions[function as usize];
    for param in &def.parameters {
        if let Some(ty) = Scalar::for_type(file, param.ty).and_then(Scalar::native_type) {
            sig.params.push(AbiParam::new(ty));
        }
    }
    sig.returns.push(AbiParam::new(types::I64));
    sig.returns.push(AbiParam::new(types::I64));
    sig
}

fn referenced_function(file: &BytecodeFile, inst: &safepoint::Instruction<'_>) -> Option<u32> {
    let a = inst.operands;
    match inst.opcode {
        Opcode::Call | Opcode::MakeClosure => Some(a[1]),
        Opcode::TailCall => Some(a[0]),
        Opcode::Const => match file.constants.get(a[1] as usize).map(|c| &c.value) {
            Some(ConstantValue::Closure(target)) => Some(*target),
            _ => None,
        },
        _ => None,
    }
}

fn mark_reachable(
    file: &BytecodeFile,
    target: u32,
    is_reachable: &mut [bool],
    pending: &mut Vec<usize>,
) {
    let target = target as usize;
    if file.functions.get(target).is_some_and(|f| eligible(f.kind)) && !is_reachable[target] {
        is_reachable[target] = true;
        pending.push(target);
    }
}

fn build_isa(opt_level: &str, regalloc: &str) -> Result<OwnedTargetIsa, JitError> {
    let mut flags = settings::builder();
    for (key, value) in [
        ("opt_level", opt_level),
        ("regalloc_algorithm", regalloc),
        (
            "enable_verifier",
            if cfg!(debug_assertions) {
                "true"
            } else {
                "false"
            },
        ),
        (
            "is_pic",
            if cfg!(target_arch = "x86_64") {
                "true"
            } else {
                "false"
            },
        ),
        ("use_colocated_libcalls", "false"),
        ("enable_probestack", "true"),
        ("probestack_strategy", "inline"),
    ] {
        flags.set(key, value).map_err(ModuleError::from)?;
    }
    cranelift_native::builder()
        .map_err(|_| JitError::UnsupportedTarget)?
        .finish(settings::Flags::new(flags))
        .map_err(|e| JitError::from(ModuleError::from(e)))
}

fn create_module(
    memory_provider: Box<dyn JITMemoryProvider + Send>,
    imports: &[(String, usize)],
) -> Result<JITModule, JitError> {
    let isa = build_isa("none", "single_pass")?;
    let mut builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
    builder.memory_provider(memory_provider);
    for (name, addr) in imports {
        builder.symbol(
            name.as_str(),
            std::ptr::with_exposed_provenance::<u8>(*addr),
        );
    }
    Ok(JITModule::new(builder))
}

fn collect_lazy_batch(
    file: &BytecodeFile,
    root: usize,
    fast_eligible: &[bool],
    code_ptrs: &[AtomicUsize],
    max_batch: usize,
) -> Result<Vec<usize>, JitError> {
    if max_batch == 0 {
        return Err(JitError::TooManyFunctions(
            (MO_LIMIT_JIT_FUNCTIONS as usize).saturating_add(1),
        ));
    }
    let mut seen = BTreeSet::new();
    let mut pending = Vec::new();
    seen.insert(root);
    pending.push(root);
    while let Some(fn_idx) = pending.pop() {
        let def = &file.functions[fn_idx];
        let mut pc = 0;
        while (pc as usize) < def.code.len() {
            let inst = safepoint::instruction(def, pc)?;
            if inst.opcode == Opcode::Call {
                let callee = inst.operands[1] as usize;
                if callee < file.functions.len()
                    && fast_eligible[callee]
                    && code_ptrs[callee].load(Ordering::Acquire) == UNCOMPILED
                    && seen.insert(callee)
                {
                    if seen.len() > max_batch {
                        return Err(JitError::TooManyFunctions(
                            (MO_LIMIT_JIT_FUNCTIONS as usize).saturating_add(1),
                        ));
                    }
                    pending.push(callee);
                }
            }
            pc = inst.next;
        }
    }
    Ok(seen.into_iter().collect())
}

fn compile_lazy_batch(
    file: &BytecodeFile,
    memory: &Executable,
    batch: &[usize],
    fast_eligible: &[bool],
    code_ptrs: &[AtomicUsize],
    fast_ptrs: &[usize],
    existing_bytes: usize,
) -> Result<(Vec<CompiledEntry>, usize), JitError> {
    let batch_set: BTreeSet<usize> = batch.iter().copied().collect();
    let mut imported_fast = BTreeSet::new();
    let mut imported_std = BTreeSet::new();
    for &fn_idx in batch {
        let def = &file.functions[fn_idx];
        let mut pc = 0;
        while (pc as usize) < def.code.len() {
            let inst = safepoint::instruction(def, pc)?;
            if inst.opcode == Opcode::Call {
                let callee = inst.operands[1] as usize;
                if callee < file.functions.len() && !batch_set.contains(&callee) {
                    if fast_ptrs[callee] > NOT_COMPILABLE {
                        imported_fast.insert(callee);
                    } else if code_ptrs[callee].load(Ordering::Acquire) > NOT_COMPILABLE {
                        imported_std.insert(callee);
                    }
                }
            }
            pc = inst.next;
        }
    }
    let mut imports = Vec::with_capacity(imported_fast.len() + imported_std.len());
    for &callee in &imported_fast {
        imports.push((format!("mo_fast_{callee}"), fast_ptrs[callee]));
    }
    for &callee in &imported_std {
        imports.push((
            format!("mo_fn_{callee}"),
            code_ptrs[callee].load(Ordering::Acquire),
        ));
    }

    let mut module = create_module(memory.memory_handle(), &imports)?;
    let mut signature = module.make_signature();
    let pointer = module.target_config().pointer_type();
    signature
        .params
        .extend([pointer, pointer, types::I32, types::I64].map(AbiParam::new));
    signature.returns.push(AbiParam::new(types::I32));

    let n = file.functions.len();
    let mut ids = vec![None; n];
    let mut fast_ids = vec![None; n];
    for &callee in &imported_fast {
        let fast_sig = fast_call_signature(file, callee as u32, &module);
        let id =
            module.declare_function(&format!("mo_fast_{callee}"), Linkage::Import, &fast_sig)?;
        fast_ids[callee] = Some(id);
    }
    for &callee in &imported_std {
        let id =
            module.declare_function(&format!("mo_fn_{callee}"), Linkage::Import, &signature)?;
        ids[callee] = Some(id);
    }
    for &fn_idx in batch {
        ids[fn_idx] = Some(module.declare_anonymous_function(&signature)?);
        if fast_eligible[fn_idx] {
            let fast_sig = fast_call_signature(file, fn_idx as u32, &module);
            fast_ids[fn_idx] = Some(module.declare_anonymous_function(&fast_sig)?);
        }
    }

    let mut compute_isa: Option<OwnedTargetIsa> = None;
    let mut context = module.make_context();
    let mut code_bytes = existing_bytes;
    for &fn_idx in batch {
        let id = ids[fn_idx].ok_or_else(|| LoadError::invalid(0, "missing batch id"))?;
        let fast_id = fast_ids[fn_idx];
        let use_speed =
            is_compute_function(&file.functions[fn_idx], fn_idx as u32, fast_id.is_some())?;
        if use_speed && compute_isa.is_none() {
            compute_isa = Some(build_isa("speed", "backtracking")?);
        }
        let opt_isa = if use_speed {
            compute_isa.as_deref()
        } else {
            None
        };
        context.func.name = UserFuncName::user(0, id.as_u32());
        context.func.signature = signature.clone();
        lower::function(
            &mut context.func,
            file,
            fn_idx as u32,
            &mut module,
            &ids,
            &fast_ids,
        )?;
        define_function(&mut module, opt_isa, &mut context, id, &mut code_bytes)?;
        module.clear_context(&mut context);
        if let Some(fast_id) = fast_id {
            context.func.name = UserFuncName::user(1, fast_id.as_u32());
            context.func.signature = fast_call_signature(file, fn_idx as u32, &module);
            lower::fast_function(
                &mut context.func,
                file,
                fn_idx as u32,
                &mut module,
                &fast_ids,
            )?;
            define_function(&mut module, opt_isa, &mut context, fast_id, &mut code_bytes)?;
            module.clear_context(&mut context);
        }
    }
    module.finalize_definitions()?;
    let mut results = Vec::with_capacity(batch.len());
    for &fn_idx in batch {
        let id = ids[fn_idx].ok_or_else(|| LoadError::invalid(0, "missing finalized id"))?;
        let std_ptr = module.get_finalized_function(id) as usize;
        let fast_ptr = fast_ids[fn_idx].map(|fid| module.get_finalized_function(fid) as usize);
        results.push(CompiledEntry {
            fn_idx,
            std_ptr,
            fast_ptr,
        });
    }
    drop(module);
    Ok((results, code_bytes))
}

fn is_compute_function(
    def: &mo_bytecode::FunctionDef,
    function: u32,
    is_fast: bool,
) -> Result<bool, LoadError> {
    let mut pc = 0;
    let mut has_self_or_tail = is_fast;
    while (pc as usize) < def.code.len() {
        let inst = safepoint::instruction(def, pc)?;
        match inst.opcode {
            Opcode::Host | Opcode::Sim => return Ok(false),
            Opcode::TailCall => has_self_or_tail = true,
            Opcode::Call if inst.operands[1] == function => has_self_or_tail = true,
            _ => {}
        }
        pc = inst.next;
    }
    Ok(has_self_or_tail || has_cfg_cycle(def)?)
}

fn compile_functions(
    file: &BytecodeFile,
    module: &mut JITModule,
    worth: &[bool],
    fast: &[bool],
) -> Result<(Box<[usize]>, usize), JitError> {
    let mut signature = module.make_signature();
    let pointer = module.target_config().pointer_type();
    signature
        .params
        .extend([pointer, pointer, types::I32, types::I64].map(AbiParam::new));
    signature.returns.push(AbiParam::new(types::I32));
    let mut ids = Vec::with_capacity(worth.len());
    let mut fast_ids = Vec::with_capacity(worth.len());
    for (idx, (&is_worth, &is_fast)) in worth.iter().zip(fast).enumerate() {
        let id = if is_worth {
            Some(module.declare_anonymous_function(&signature)?)
        } else {
            None
        };
        let fast_id = if is_fast {
            let fast_sig = fast_call_signature(file, idx as u32, module);
            Some(module.declare_anonymous_function(&fast_sig)?)
        } else {
            None
        };
        ids.push(id);
        fast_ids.push(fast_id);
    }
    let mut compute_isa: Option<OwnedTargetIsa> = None;
    let mut context = module.make_context();
    let mut code_bytes = 0;
    for (function, (&id, &fast_id)) in ids.iter().zip(&fast_ids).enumerate() {
        let use_speed = (id.is_some() || fast_id.is_some())
            && is_compute_function(
                &file.functions[function],
                function as u32,
                fast_id.is_some(),
            )?;
        if use_speed && compute_isa.is_none() {
            compute_isa = Some(build_isa("speed", "backtracking")?);
        }
        if let Some(id) = id {
            context.func.name = UserFuncName::user(0, id.as_u32());
            context.func.signature = signature.clone();
            lower::function(
                &mut context.func,
                file,
                function as u32,
                module,
                &ids,
                &fast_ids,
            )?;
            let opt_isa = if use_speed {
                compute_isa.as_deref()
            } else {
                None
            };
            define_function(module, opt_isa, &mut context, id, &mut code_bytes)?;
            module.clear_context(&mut context);
        }
        if let Some(fast_id) = fast_id {
            context.func.name = UserFuncName::user(1, fast_id.as_u32());
            context.func.signature = fast_call_signature(file, function as u32, module);
            lower::fast_function(&mut context.func, file, function as u32, module, &fast_ids)?;
            let opt_isa = if use_speed {
                compute_isa.as_deref()
            } else {
                None
            };
            define_function(module, opt_isa, &mut context, fast_id, &mut code_bytes)?;
            module.clear_context(&mut context);
        }
    }
    module.finalize_definitions()?;
    let code_ptrs = ids
        .into_iter()
        .map(|id| id.map_or(0, |id| module.get_finalized_function(id) as usize))
        .collect();
    Ok((code_ptrs, code_bytes))
}

fn define_function(
    module: &mut JITModule,
    override_isa: Option<&dyn TargetIsa>,
    context: &mut cranelift_codegen::Context,
    id: FuncId,
    code_bytes: &mut usize,
) -> Result<(), JitError> {
    let isa = override_isa.unwrap_or_else(|| module.isa());
    context
        .compile(isa, &mut ControlPlane::default())
        .map_err(|e| ModuleError::Compilation(e.inner))?;
    let code = context
        .compiled_code()
        .ok_or_else(|| LoadError::invalid(0, "missing native code"))?;
    let bytes = code.code_buffer();
    *code_bytes += bytes.len();
    if *code_bytes > MO_LIMIT_JIT_CODE_BYTES as usize {
        return Err(JitError::CodeBudgetExceeded(*code_bytes));
    }
    let relocs: Vec<_> = code
        .buffer
        .relocs()
        .iter()
        .map(|reloc| ModuleReloc::from_mach_reloc(reloc, &context.func, id))
        .collect();
    module.define_function_bytes(id, u64::from(code.buffer.min_alignment), bytes, &relocs)?;
    Ok(())
}
