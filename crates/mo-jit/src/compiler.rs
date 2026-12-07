#![forbid(unsafe_code)]

use std::sync::Mutex;

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::{AbiParam, UserFuncName, types};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Module, ModuleError, ModuleReloc};
use mo_bytecode::{BytecodeFile, ConstantValue, FunctionKind, LoadError};
use mo_def::Opcode;
use mo_def::limits::{MO_LIMIT_JIT_CODE_BYTES, MO_LIMIT_JIT_FUNCTIONS};

use crate::{Executable, JitExit, JitHelperTable, call_entry, lower, safepoint};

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
    pub fn compile(file: &BytecodeFile) -> Result<Self, JitError> {
        if !host_supports_jit() {
            return Err(JitError::UnsupportedTarget);
        }
        let reachable = reachable_functions(file)?;
        let compiled_functions = reachable.iter().filter(|&&reaches| reaches).count();
        if compiled_functions > MO_LIMIT_JIT_FUNCTIONS as usize {
            return Err(JitError::TooManyFunctions(compiled_functions));
        }

        let mut owned = Executable(Mutex::new(Some(create_module()?)));
        let module = owned
            .0
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            .ok_or(JitError::UnsupportedTarget)?;
        let (code_ptrs, code_bytes) = compile_functions(file, module, &reachable)?;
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

fn create_module() -> Result<JITModule, JitError> {
    let mut flags = settings::builder();
    for (key, value) in [
        ("opt_level", "speed"),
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
    let isa = cranelift_native::builder()
        .map_err(|_| JitError::UnsupportedTarget)?
        .finish(settings::Flags::new(flags))
        .map_err(ModuleError::from)?;
    Ok(JITModule::new(JITBuilder::with_isa(
        isa,
        cranelift_module::default_libcall_names(),
    )))
}

fn compile_functions(
    file: &BytecodeFile,
    module: &mut JITModule,
    reachable: &[bool],
) -> Result<(Box<[usize]>, usize), JitError> {
    let mut signature = module.make_signature();
    let pointer = module.target_config().pointer_type();
    signature
        .params
        .extend([pointer, pointer, types::I32, types::I64].map(AbiParam::new));
    signature.returns.push(AbiParam::new(types::I32));
    let mut ids = Vec::with_capacity(reachable.len());
    for &reachable in reachable {
        let id = if reachable {
            Some(module.declare_anonymous_function(&signature)?)
        } else {
            None
        };
        ids.push(id);
    }
    let mut context = module.make_context();
    let mut code_bytes = 0;
    for (function, id) in ids.iter().enumerate() {
        let Some(id) = *id else { continue };
        context.func.name = UserFuncName::user(0, id.as_u32());
        context.func.signature = signature.clone();
        lower::function(&mut context.func, file, function as u32, module, &ids)?;
        define_function(module, &mut context, id, &mut code_bytes)?;
        module.clear_context(&mut context);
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
    context: &mut cranelift_codegen::Context,
    id: FuncId,
    code_bytes: &mut usize,
) -> Result<(), JitError> {
    context
        .compile(module.isa(), &mut ControlPlane::default())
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
