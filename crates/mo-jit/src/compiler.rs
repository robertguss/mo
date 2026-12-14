#![forbid(unsafe_code)]

use std::sync::Mutex;

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::{AbiParam, Signature, UserFuncName, types};
use cranelift_codegen::isa::{OwnedTargetIsa, TargetIsa};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Module, ModuleError, ModuleReloc};
use mo_bytecode::{BytecodeFile, ConstantValue, FunctionKind, LoadError, VerifiedBytecode};
use mo_def::Opcode;
use mo_def::limits::{MO_LIMIT_JIT_CODE_BYTES, MO_LIMIT_JIT_FUNCTIONS};

use crate::safepoint::{self, Scalar};
use crate::{Executable, JitExit, JitHelperTable, call_entry, lower};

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

pub struct CompiledJitImage {
    _module: Executable,
    code_ptrs: Box<[usize]>,
    code_bytes: usize,
    compiled_functions: usize,
}

impl CompiledJitImage {
    pub fn compile(file: &VerifiedBytecode) -> Result<Self, JitError> {
        if !host_supports_jit() {
            return Err(JitError::UnsupportedTarget);
        }
        let reachable = reachable_functions(file)?;
        let worth = worth_compiling(file, &reachable)?;
        let compiled_functions = worth.iter().filter(|&&w| w).count();
        if compiled_functions > MO_LIMIT_JIT_FUNCTIONS as usize {
            return Err(JitError::TooManyFunctions(compiled_functions));
        }
        if compiled_functions == 0 {
            return Ok(Self {
                _module: Executable(Mutex::new(None)),
                code_ptrs: Box::new([]),
                code_bytes: 0,
                compiled_functions: 0,
            });
        }

        let fast = fast_call_eligible(file, &worth)?;
        let mut owned = Executable(Mutex::new(Some(create_module()?)));
        let module = owned
            .0
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            .ok_or(JitError::UnsupportedTarget)?;
        let (code_ptrs, code_bytes) = compile_functions(file, module, &worth, &fast)?;
        Ok(Self {
            _module: owned,
            code_ptrs,
            code_bytes,
            compiled_functions,
        })
    }

    #[must_use]
    pub const fn code_bytes(&self) -> usize {
        self.code_bytes
    }

    #[must_use]
    pub const fn compiled_functions(&self) -> usize {
        self.compiled_functions
    }

    #[must_use]
    pub fn can_enter(&self, function: u32) -> bool {
        self.address(function).is_some()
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
            .copied()
            .filter(|&address| address != 0)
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

fn fast_call_eligible(file: &BytecodeFile, worth: &[bool]) -> Result<Vec<bool>, LoadError> {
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
    loop {
        let mut changed = false;
        for i in 0..n {
            if fast[i] && call_edges[i].iter().any(|&callee| !fast[callee]) {
                fast[i] = false;
                changed = true;
            }
        }
        if !changed {
            return Ok(fast);
        }
    }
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

fn create_module() -> Result<JITModule, JitError> {
    let isa = build_isa("none", "single_pass")?;
    Ok(JITModule::new(JITBuilder::with_isa(
        isa,
        cranelift_module::default_libcall_names(),
    )))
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
