#![forbid(unsafe_code)]

use std::sync::Mutex;

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::{AbiParam, UserFuncName, types};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Module, ModuleError, ModuleReloc};
use mo_bytecode::{BytecodeFile, FunctionKind, LoadError};
use mo_def::limits::{MO_LIMIT_JIT_CODE_BYTES, MO_LIMIT_JIT_FUNCTIONS};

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
    Module(#[from] ModuleError),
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
        let compiled_functions = file.functions.iter().filter(|f| eligible(f.kind)).count();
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
        let (code_ptrs, code_bytes) = compile_functions(file, module)?;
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
) -> Result<(Box<[usize]>, usize), JitError> {
    let mut signature = module.make_signature();
    let pointer = module.target_config().pointer_type();
    signature
        .params
        .extend([pointer, pointer, types::I32, types::I64].map(AbiParam::new));
    signature.returns.push(AbiParam::new(types::I32));
    let ids: Vec<_> = file
        .functions
        .iter()
        .map(|f| {
            eligible(f.kind)
                .then(|| module.declare_anonymous_function(&signature))
                .transpose()
        })
        .collect::<Result<_, _>>()?;
    let mut context = module.make_context();
    let mut code_bytes = 0;
    for (function, id) in ids.iter().enumerate() {
        let Some(id) = *id else { continue };
        context.func.name = UserFuncName::user(0, id.as_u32());
        context.func.signature = signature.clone();
        lower::function(
            &mut context.func,
            file,
            function as u32,
            module.target_config(),
        )?;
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
