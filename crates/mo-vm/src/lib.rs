#![forbid(unsafe_code)]

pub mod actor_bridge;
pub mod actor_core;
pub mod actor_sim;
mod code_server;
mod coverage;
mod decode;
mod engine;
mod fast_exec;
#[cfg(test)]
mod fuzz_tests;
#[cfg(feature = "jit")]
mod jit_runtime;
mod number;
pub mod rewind;
mod scheduler;
mod spawn_seed;
mod swap_state;
pub mod upgrade_bridge;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub use actor_bridge::{ActorBackend, ActorCallReply, ActorReplySink};
pub use coverage::{CoverageCollector, FunctionCoverage};
pub use engine::{Engine, EngineError};
pub use scheduler::{
    SimConfig, SimFaultEvent, SimReport, SimTraceEvent, make_simulated_processes_capability,
};
pub use upgrade_bridge::{
    CodeUpgradeHandle, CodeUpgradeReceiver, DrainOutcome, PendingActivateHandle,
    PendingDrainHandle, PreparedUpgrade, code_upgrade_channel,
};

use crate::decode::DecodedCache;
use crate::scheduler::{
    BlockingIoSuspend, ClockSleepRequest, ProcessOpRequest, SimCallSuspend, StepOutcome,
};
use mo_bytecode::{
    AnchorExpectation, BytecodeFile, Capability, CaseShape, ConstantValue, FunctionKind,
    LayoutKind, ParamOwnership, TypeKind, VerifiedBytecode,
};

use mo_def::limits::{MO_DEFAULT_CALL_DEPTH, MO_DEFAULT_HEAP_SIZE, MO_DEFAULT_STACK_SIZE};
use mo_def::{HostOpId, Opcode, PrimId, SimOpId};
use mo_heap::equal::value_equal;
use mo_heap::print::value_print_literal;
use mo_heap::{Heap, HeapObj, Value};
use mo_host::{HostContext, HostError};
use mo_prim::PrimError;

const FRAME_HEADER_BYTES: usize = 80;
const CELL_AND_STATE_BYTES: usize = 17;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub stack_size: usize,
    pub call_depth: u32,
    pub heap_size: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            stack_size: MO_DEFAULT_STACK_SIZE as usize,
            call_depth: MO_DEFAULT_CALL_DEPTH as u32,
            heap_size: MO_DEFAULT_HEAP_SIZE as usize,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefectFrame {
    pub function: u32,
    pub pc: u32,
    pub span: Option<(u32, u32, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefectVariable {
    pub name: String,
    pub value: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Defect {
    pub reason: String,
    pub limit_name: Option<&'static str>,
    pub limit: usize,
    pub detail: Option<String>,
    pub frames: Vec<DefectFrame>,
    pub variables: Vec<DefectVariable>,
    pub variables_unavailable: bool,
}

pub enum Outcome {
    Returned(Value),
    Failed(Defect),
    Stopped(Defect),
}

pub enum ControlledOutcome {
    Returned(Value),
    Failed(Defect),
    Stopped(Defect),
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct VmTrace {
    pub entered: Option<Vec<bool>>,
    pub coverage: Option<CoverageCollector>,
    pub steps: u64,
    pub limit: u64,
}

pub const VM_OBSERVED_CALLS: usize = 64;
pub const VM_OBSERVED_PENDING: usize = 16;

#[derive(Clone)]
pub struct ObservedCall {
    pub arguments: Vec<Value>,
    pub result: Value,
}

pub struct CallObserver {
    pub target: u32,
    pub calls: Vec<ObservedCall>,
    pending: Vec<(usize, Vec<Value>)>,
}

impl CallObserver {
    #[must_use]
    pub fn new(target: u32) -> Self {
        Self {
            target,
            calls: Vec::new(),
            pending: Vec::new(),
        }
    }

    pub fn clear(&mut self) {
        self.pending.clear();
        self.calls.clear();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegState {
    Undefined,
    Value,
    Owned,
    Borrowed,
    Moved,
    Token,
}

#[derive(Clone)]
pub(crate) struct Frame {
    pub(crate) function: u32,
    pub(crate) pc: u32,
    pub(crate) destination: u32,
    pub(crate) resume_pc: u32,
    pub(crate) resume_ip: u32,
    pub(crate) frame_bytes: usize,
    pub(crate) base: usize,
    pub(crate) reg_count: usize,
}

pub(crate) struct VmStack {
    pub(crate) frames: Vec<Frame>,
    pub(crate) regs: Vec<Value>,
    pub(crate) states: Vec<RegState>,
    pub(crate) scratch_args: Vec<Value>,
}

impl VmStack {
    pub(crate) fn with_initial_frame(
        file: &BytecodeFile,
        fn_idx: u32,
        args: Vec<Value>,
        bytes: usize,
    ) -> Self {
        let fn_def = &file.functions[fn_idx as usize];
        let reg_count = fn_def.register_types.len();
        let mut regs = vec![Value::Unit; reg_count];
        let mut states = vec![RegState::Undefined; reg_count];
        for (i, (param, val)) in fn_def.parameters.iter().zip(args).enumerate() {
            regs[i] = val;
            states[i] = if file.types.is_reference(param.ty) {
                match param.ownership {
                    ParamOwnership::Owned => RegState::Owned,
                    ParamOwnership::Borrowed => RegState::Borrowed,
                }
            } else {
                RegState::Value
            };
        }
        Self {
            frames: vec![Frame {
                function: fn_idx,
                pc: 0,
                destination: 0,
                resume_pc: 0,
                resume_ip: u32::MAX,
                frame_bytes: bytes,
                base: 0,
                reg_count,
            }],
            regs,
            states,
            scratch_args: Vec::with_capacity(16),
        }
    }
}

pub(crate) const fn frame_size_bytes(register_count: usize) -> usize {
    (FRAME_HEADER_BYTES + register_count * CELL_AND_STATE_BYTES + 7) & !7
}

pub fn default_scheduler_workers() -> usize {
    let max_workers = mo_def::limits::MO_LIMIT_SCHEDULER_WORKERS_MAX as usize;
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .clamp(1, max_workers)
}

#[derive(Clone)]
pub struct SharedNativeCode {
    program_checksum: u64,
    header_checksum: u64,
    function_count: usize,
    #[cfg(feature = "jit")]
    native: jit_runtime::NativeCode,
}

impl SharedNativeCode {
    #[must_use]
    pub fn matches_file(&self, file: &VerifiedBytecode) -> bool {
        self.program_checksum == file.program_checksum
            && self.header_checksum == file.header.checksum
            && self.function_count == file.functions.len()
    }

    #[must_use]
    pub fn ptr_id(&self) -> usize {
        #[cfg(feature = "jit")]
        {
            Arc::as_ptr(&self.native) as usize
        }
        #[cfg(not(feature = "jit"))]
        {
            0
        }
    }
}

pub struct Image {
    engine: Engine,
    #[cfg(feature = "jit")]
    native: jit_runtime::NativeCode,
    file: VerifiedBytecode,
    decoded: Arc<DecodedCache>,
    _image_heap: Heap,
    constants: Vec<Value>,
    globals: Vec<Option<Value>>,
    captureless_closures: HashMap<u32, Value>,
    trace: Option<RefCell<VmTrace>>,
}

type InitBudgetResult = Result<(Image, Option<u64>), Box<(VerifiedBytecode, bool, Defect)>>;

struct MaterializedConstants {
    image_heap: Heap,
    captureless_closures: HashMap<u32, Value>,
    constants: Vec<Value>,
}

impl Image {
    pub fn init(
        file: VerifiedBytecode,
        limits: Limits,
    ) -> Result<Self, Box<(VerifiedBytecode, Defect)>> {
        Self::init_with_budget(file, limits, None, None)
            .map(|(img, _)| img)
            .map_err(|boxed| Box::new((boxed.0, boxed.2)))
    }

    pub fn init_bounded(
        file: VerifiedBytecode,
        limits: Limits,
        max_steps: u64,
    ) -> Result<Self, Box<(VerifiedBytecode, Defect)>> {
        Self::init_with_budget(file, limits, Some(max_steps), None)
            .map(|(img, _)| img)
            .map_err(|boxed| Box::new((boxed.0, boxed.2)))
    }

    pub fn init_bounded_remaining(
        file: VerifiedBytecode,
        limits: Limits,
        max_steps: u64,
    ) -> Result<(Self, u64), Box<(VerifiedBytecode, Defect)>> {
        Self::init_with_budget(file, limits, Some(max_steps), None)
            .map(|(img, remaining)| (img, remaining.unwrap_or(0)))
            .map_err(|boxed| Box::new((boxed.0, boxed.2)))
    }

    pub fn init_bounded_detailed(
        file: VerifiedBytecode,
        limits: Limits,
        max_steps: u64,
    ) -> Result<Self, Box<(VerifiedBytecode, bool, Defect)>> {
        Self::init_with_budget(file, limits, Some(max_steps), None).map(|(img, _)| img)
    }

    pub fn init_traced(
        file: VerifiedBytecode,
        limits: Limits,
        trace: VmTrace,
    ) -> Result<Self, Box<(VerifiedBytecode, Defect)>> {
        Self::init_with_budget(file, limits, None, Some(trace))
            .map(|(img, _)| img)
            .map_err(|boxed| Box::new((boxed.0, boxed.2)))
    }

    pub fn set_trace_check(&self, limit: u64, clear_entered: bool) {
        if let Some(ref cell) = self.trace {
            let mut tr = cell.borrow_mut();
            tr.steps = 0;
            tr.limit = limit;
            if clear_entered && let Some(ref mut entered) = tr.entered {
                entered.fill(false);
            }
        }
    }

    pub fn enable_coverage(&mut self, collector: CoverageCollector) {
        let trace = self.trace.get_or_insert_with(|| {
            RefCell::new(VmTrace {
                entered: None,
                coverage: None,
                steps: 0,
                limit: u64::MAX,
            })
        });
        trace.get_mut().coverage = Some(collector);
    }

    #[must_use]
    pub fn trace_steps(&self) -> u64 {
        self.trace.as_ref().map_or(0, |c| c.borrow().steps)
    }

    #[must_use]
    pub fn trace_entered(&self) -> Option<Vec<bool>> {
        self.trace.as_ref().and_then(|c| c.borrow().entered.clone())
    }

    fn materialize_image_constants(
        file: &BytecodeFile,
        limits: Limits,
    ) -> Result<MaterializedConstants, Box<Defect>> {
        let image_heap = Heap::new(limits.heap_size);
        let mut captureless_closures = HashMap::new();
        for (idx, layout) in file.types.layouts.iter().enumerate() {
            if layout.kind == LayoutKind::Closure && layout.fields.is_empty() {
                let closure = image_heap
                    .alloc_closure(idx as u32, layout.function, Vec::new())
                    .map_err(|_| Box::new(oom_defect(limits.heap_size)))?;
                image_heap.make_immortal(&closure);
                captureless_closures.insert(layout.function, closure);
            }
        }

        let mut constants = Vec::with_capacity(file.constants.len());
        for c in &file.constants {
            let kind = file.types.get(c.ty).kind;
            let val = match &c.value {
                ConstantValue::Immediate64(bytes) => match kind {
                    TypeKind::Unit => Value::Unit,
                    TypeKind::Bool => Value::Bool(bytes[0] != 0),
                    TypeKind::Byte => Value::Byte(bytes[0]),
                    TypeKind::Int => Value::Int(i64::from_le_bytes(*bytes)),
                    TypeKind::Float => Value::Float(f64::from_le_bytes(*bytes)),
                    TypeKind::Char => {
                        let code = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                        #[expect(
                            clippy::expect_used,
                            reason = "bytecode validator checks Char constant is a valid Unicode scalar"
                        )]
                        let ch = char::from_u32(code).expect("validated char");
                        Value::Char(ch)
                    }
                    TypeKind::Time => Value::Time(i64::from_le_bytes(*bytes)),
                    TypeKind::Duration => Value::Duration(i64::from_le_bytes(*bytes)),
                    _ => unreachable!("unexpected Immediate64 kind {kind:?}"),
                },
                ConstantValue::Decimal128(bytes) => image_heap
                    .decimal(i128::from_le_bytes(*bytes))
                    .map_err(|_| Box::new(oom_defect(limits.heap_size)))?,
                ConstantValue::Text(str_idx) => image_heap
                    .alloc_text(file.string(*str_idx).to_string())
                    .map_err(|_| Box::new(oom_defect(limits.heap_size)))?,
                ConstantValue::Bytes(raw) => image_heap
                    .alloc_bytes(raw.clone())
                    .map_err(|_| Box::new(oom_defect(limits.heap_size)))?,
                ConstantValue::BigInt { sign, magnitude } => image_heap
                    .alloc_bigint(*sign, magnitude.clone())
                    .map_err(|_| Box::new(oom_defect(limits.heap_size)))?,
                ConstantValue::Closure(fn_idx) => match captureless_closures.get(fn_idx) {
                    Some(v) => v.clone(),
                    None => {
                        #[expect(
                            clippy::expect_used,
                            reason = "verified bytecode guarantees closure constant has a closure layout"
                        )]
                        let layout_idx = file
                            .types
                            .find_closure_layout(*fn_idx)
                            .expect("closure constant layout");
                        image_heap
                            .alloc_closure(layout_idx, *fn_idx, Vec::new())
                            .map_err(|_| Box::new(oom_defect(limits.heap_size)))?
                    }
                },
            };
            image_heap.make_immortal(&val);
            constants.push(val);
        }
        Ok(MaterializedConstants {
            image_heap,
            captureless_closures,
            constants,
        })
    }

    fn init_with_budget(
        file: VerifiedBytecode,
        limits: Limits,
        mut budget: Option<u64>,
        trace: Option<VmTrace>,
    ) -> InitBudgetResult {
        let MaterializedConstants {
            image_heap,
            captureless_closures,
            constants,
        } = match Self::materialize_image_constants(&file, limits) {
            Ok(v) => v,
            Err(d) => return Err(Box::new((file, false, *d))),
        };

        let globals = vec![None; file.globals.len()];
        let decoded = Arc::new(DecodedCache::new(file.functions.len()));
        let mut image = Self {
            engine: Engine::Vm,
            #[cfg(feature = "jit")]
            native: Default::default(),
            file,
            decoded,
            _image_heap: image_heap,
            constants,
            globals,
            captureless_closures,
            trace: trace.map(RefCell::new),
        };

        let init_fns: Vec<u32> = image.file.init.clone();
        for fn_idx in init_fns {
            let outcome = run_init_function(&mut image, limits, fn_idx, &mut budget);
            match outcome {
                Outcome::Returned(_) => {}
                Outcome::Failed(d) => {
                    return Err(Box::new((image.file, true, d)));
                }
                Outcome::Stopped(d) => {
                    return Err(Box::new((image.file, false, d)));
                }
            }
        }

        Ok((image, budget))
    }

    pub(crate) fn init_worker(
        file: VerifiedBytecode,
        decoded: Arc<DecodedCache>,
        limits: Limits,
        max_steps: Option<u64>,
    ) -> Result<Self, Box<Defect>> {
        let MaterializedConstants {
            image_heap,
            captureless_closures,
            constants,
        } = Self::materialize_image_constants(&file, limits)?;

        let globals = vec![None; file.globals.len()];
        let mut image = Self {
            engine: Engine::Vm,
            #[cfg(feature = "jit")]
            native: Default::default(),
            file,
            decoded,
            _image_heap: image_heap,
            constants,
            globals,
            captureless_closures,
            trace: None,
        };
        let init_fns: Vec<u32> = image.file.init.clone();
        let mut budget = max_steps;
        for fn_idx in init_fns {
            match run_init_function(&mut image, limits, fn_idx, &mut budget) {
                Outcome::Returned(_) => {}
                Outcome::Failed(d) | Outcome::Stopped(d) => return Err(Box::new(d)),
            }
        }
        Ok(image)
    }

    pub(crate) fn shared_file(&self) -> VerifiedBytecode {
        self.file.clone()
    }

    pub(crate) fn shared_decoded(&self) -> Arc<DecodedCache> {
        Arc::clone(&self.decoded)
    }

    #[must_use]
    pub fn engine(&self) -> Engine {
        self.engine
    }

    #[must_use]
    pub fn shared_native_code(&self) -> SharedNativeCode {
        SharedNativeCode {
            program_checksum: self.file.program_checksum,
            header_checksum: self.file.header.checksum,
            function_count: self.file.functions.len(),
            #[cfg(feature = "jit")]
            native: Arc::clone(&self.native),
        }
    }

    pub fn attach_shared_native(&mut self, shared: &SharedNativeCode) -> bool {
        if !shared.matches_file(&self.file) {
            return false;
        }
        #[cfg(feature = "jit")]
        {
            self.native = Arc::clone(&shared.native);
        }
        true
    }

    pub fn set_engine(&mut self, engine: Engine) -> Result<(), EngineError> {
        self.prepare_engine(engine)?;
        self.engine = engine;
        Ok(())
    }

    pub fn set_engine_eager(&mut self, engine: Engine) -> Result<(), EngineError> {
        self.prepare_engine_eager(engine)?;
        self.engine = engine;
        Ok(())
    }

    fn prepare_engine(&self, engine: Engine) -> Result<(), EngineError> {
        if !engine.is_available() {
            return Err(EngineError::Unavailable);
        }
        #[cfg(feature = "jit")]
        if engine == Engine::Jit {
            self.native
                .get_or_init(|| jit_runtime::compile_lazy(&self.file))
                .as_ref()
                .map_err(|error| EngineError::Compile(Arc::clone(error)))?;
        }
        Ok(())
    }

    fn prepare_engine_eager(&self, engine: Engine) -> Result<(), EngineError> {
        if !engine.is_available() {
            return Err(EngineError::Unavailable);
        }
        #[cfg(feature = "jit")]
        if engine == Engine::Jit {
            self.native
                .get_or_init(|| jit_runtime::compile_eager(&self.file))
                .as_ref()
                .map_err(|error| EngineError::Compile(Arc::clone(error)))?;
        }
        Ok(())
    }

    #[cfg(feature = "jit")]
    fn native_for(&self, engine: Engine) -> Option<&mo_jit::CompiledJitImage> {
        if engine == Engine::Jit {
            self.native.get()?.as_ref().ok()?.as_ref()
        } else {
            None
        }
    }

    pub fn file(&self) -> &BytecodeFile {
        &self.file
    }

    pub fn verified_file(&self) -> &VerifiedBytecode {
        &self.file
    }

    #[must_use]
    pub fn global(&self, idx: u32) -> Option<Value> {
        self.globals.get(idx as usize).and_then(Option::clone)
    }

    pub fn find_main_entry(&self) -> Option<u32> {
        if self.file.modules.is_empty() {
            return None;
        }
        let mod0 = self.file.string(self.file.modules[0].name);
        let want = format!("{mod0}.main.entry");
        for (i, f) in self.file.functions.iter().enumerate() {
            if f.module == 0 && f.kind == FunctionKind::Function && self.file.string(f.name) == want
            {
                return Some(i as u32);
            }
        }
        None
    }

    pub fn test_and_example_functions(&self) -> Vec<u32> {
        self.file
            .functions
            .iter()
            .enumerate()
            .filter_map(|(i, f)| {
                matches!(f.kind, FunctionKind::Test | FunctionKind::Example).then_some(i as u32)
            })
            .collect()
    }

    pub fn anchor_functions(&self) -> Vec<(u32, AnchorExpectation)> {
        Self::anchor_functions_in_file(&self.file)
    }

    pub fn anchor_functions_in_file(file: &BytecodeFile) -> Vec<(u32, AnchorExpectation)> {
        let mut out = Vec::new();
        for (i, f) in file.functions.iter().enumerate() {
            if f.kind == FunctionKind::Anchor {
                let exp = file.debug[i].expectation;
                if matches!(exp, AnchorExpectation::Allows | AnchorExpectation::Forbids) {
                    out.push((i as u32, exp));
                }
            } else if f.kind == FunctionKind::Function
                && f.parameters.is_empty()
                && file.types.get(f.result_type).kind == TypeKind::Int
            {
                let name = file.string(f.name);
                if let Some(idx) = name.find(".service.promise.") {
                    let tail = &name[idx + ".service.promise.".len()..];
                    if tail.contains(".allows.") {
                        out.push((i as u32, AnchorExpectation::Allows));
                    } else if tail.contains(".forbids.") {
                        out.push((i as u32, AnchorExpectation::Forbids));
                    }
                }
            }
        }
        out
    }
}

pub struct UpgradableMainConfig {
    pub image: Image,
    pub main_fn: u32,
    pub actors_by_name: HashMap<String, u32>,
    pub external_actors: HashMap<u32, Arc<dyn ActorBackend>>,
    pub limits: Limits,
    pub scheduler_workers: usize,
    pub actor_call_timeout: Option<Duration>,
}

pub(crate) fn build_main_entry_stack(
    image: &Image,
    main_fn: u32,
    _actors_by_name: &HashMap<String, u32>,
    external_actors: &HashMap<u32, Arc<dyn ActorBackend>>,
    heap: &Heap,
    host: &mut HostContext,
    limits: Limits,
) -> Result<(VmStack, usize), Box<Defect>> {
    let fn_def = &image.file.functions[main_fn as usize];
    let bytes = frame_size_bytes(fn_def.register_types.len());
    if limits.call_depth < 1 {
        return Err(Box::new(Defect {
            reason: "out of stack".to_string(),
            limit_name: Some("--max-depth"),
            limit: limits.call_depth as usize,
            detail: None,
            frames: Vec::new(),
            variables: Vec::new(),
            variables_unavailable: false,
        }));
    }
    if bytes > limits.stack_size {
        return Err(Box::new(Defect {
            reason: "out of stack".to_string(),
            limit_name: Some("--max-stack"),
            limit: limits.stack_size,
            detail: None,
            frames: Vec::new(),
            variables: Vec::new(),
            variables_unavailable: false,
        }));
    }
    let replaying = host.trace_player().is_some();
    let mut caps_by_kind: HashMap<u32, Value> = HashMap::new();
    let mut args = Vec::with_capacity(fn_def.parameters.len());
    for (param_idx, p) in fn_def.parameters.iter().enumerate() {
        let cap_kind = image.file.types.get(p.ty).capability;
        let cap_val = if cap_kind == Some(Capability::Simulation) {
            if replaying {
                heap.alloc_capability(
                    Capability::Simulation,
                    p.ty,
                    std::rc::Rc::new(mo_host::ReplayHandleCap { id: 0 }),
                )
                .map_err(|e| Box::new(host_error_to_defect(e.into(), limits.heap_size)))?
            } else {
                let Some(svc_idx) = actor_bridge::find_actor_service_for_param(
                    &image.file,
                    main_fn,
                    param_idx as u32,
                ) else {
                    return Err(Box::new(Defect {
                        reason: "unknown actor parameter in main".to_string(),
                        limit_name: None,
                        limit: 0,
                        detail: None,
                        frames: Vec::new(),
                        variables: Vec::new(),
                        variables_unavailable: false,
                    }));
                };
                let actor_res = if let Some(backend) = external_actors.get(&svc_idx) {
                    actor_bridge::make_external_actor_capability(
                        heap,
                        p.ty,
                        svc_idx,
                        Arc::clone(backend),
                    )
                } else {
                    Err("durable actor requires mo serve".to_string())
                };
                actor_res.map_err(|reason| {
                    Box::new(Defect {
                        reason,
                        limit_name: None,
                        limit: 0,
                        detail: None,
                        frames: Vec::new(),
                        variables: Vec::new(),
                        variables_unavailable: false,
                    })
                })?
            }
        } else if let Some(existing) = caps_by_kind.get(&p.ty) {
            existing.clone()
        } else {
            let v = if cap_kind == Some(Capability::Processes) {
                scheduler::make_real_processes_capability(heap, p.ty).map_err(|_| {
                    Box::new(host_error_to_defect(
                        HostError::OutOfMemory {
                            value_bytes_limit: false,
                        },
                        limits.heap_size,
                    ))
                })?
            } else {
                host.make_real_capability(heap, &image.file.types, p.ty)
                    .map_err(|e| Box::new(host_error_to_defect(e, limits.heap_size)))?
            };
            caps_by_kind.insert(p.ty, v.clone());
            v
        };
        args.push(cap_val);
    }
    if let Some(ref cell) = image.trace {
        let mut tr = cell.borrow_mut();
        if let Some(ref mut entered) = tr.entered
            && let Some(slot) = entered.get_mut(main_fn as usize)
        {
            *slot = true;
        }
    }
    let stack = VmStack::with_initial_frame(&image.file, main_fn, args, bytes);
    Ok((stack, bytes))
}

fn oom_defect(limit: usize) -> Defect {
    Defect {
        reason: "running out of memory".to_string(),
        limit_name: Some("--max-heap"),
        limit,
        detail: None,
        frames: Vec::new(),
        variables: Vec::new(),
        variables_unavailable: false,
    }
}

fn run_init_function(
    image: &mut Image,
    limits: Limits,
    fn_idx: u32,
    budget: &mut Option<u64>,
) -> Outcome {
    let mut host = HostContext::stdio(Vec::new(), Vec::new());

    let fn_def = &image.file.functions[fn_idx as usize];
    let bytes = frame_size_bytes(fn_def.register_types.len());
    if limits.call_depth < 1 {
        return Outcome::Stopped(Defect {
            reason: "out of stack".to_string(),
            limit_name: Some("--max-depth"),
            limit: limits.call_depth as usize,
            detail: None,
            frames: Vec::new(),
            variables: Vec::new(),
            variables_unavailable: false,
        });
    }
    if bytes > limits.stack_size {
        return Outcome::Stopped(Defect {
            reason: "out of stack".to_string(),
            limit_name: Some("--max-stack"),
            limit: limits.stack_size,
            detail: None,
            frames: Vec::new(),
            variables: Vec::new(),
            variables_unavailable: false,
        });
    }
    if let Some(ref cell) = image.trace {
        let mut tr = cell.borrow_mut();
        if let Some(ref mut entered) = tr.entered
            && let Some(slot) = entered.get_mut(fn_idx as usize)
        {
            *slot = true;
        }
    }
    let mut stack = VmStack::with_initial_frame(&image.file, fn_idx, Vec::new(), bytes);
    let mut stack_bytes: usize = bytes;

    let mut ctx = ExecCtx {
        #[cfg(feature = "jit")]
        native: None,
        file: &image.file,
        decoded: &image.decoded,
        constants: &image.constants,
        captureless: &image.captureless_closures,
        globals: Globals::Mutable(&mut image.globals),
        heap: &image._image_heap,
        host: &mut host,
        limits,
        stack: &mut stack,
        stack_bytes: &mut stack_bytes,
        work_remaining: *budget,
        reductions_left: None,
        can_suspend: false,
        offload_blocking_io: false,
        offload_sim_calls: false,
        keep_running: None,
        trace: image.trace.as_ref(),
        observer: None,
        pause_at_step: None,
        steps_done: 0,
        captured: None,
        inspect_target: None,
        inspected: None,
    };
    let initial_budget = *budget;
    let outcome = match ctx.run_controlled() {
        ControlledOutcome::Returned(v) => Outcome::Returned(v),
        ControlledOutcome::Failed(d) => Outcome::Failed(d),
        ControlledOutcome::Stopped(d) => Outcome::Stopped(d),
        ControlledOutcome::Cancelled => Outcome::Stopped(
            ctx.build_defect(
                "out of work: instruction budget exhausted".to_string(),
                initial_budget.map(|_| "--max-work"),
                initial_budget
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(0),
                None,
            ),
        ),
    };
    *budget = ctx.work_remaining;
    outcome
}

pub struct Process<'a> {
    image: &'a Image,
    engine: Engine,
    heap: Heap,
    limits: Limits,
    host: HostContext,
    sim_config: Option<SimConfig>,
    last_sim_report: Option<SimReport>,
    external_actors: HashMap<u32, Arc<dyn ActorBackend>>,
    scheduler_workers: usize,
    actor_call_timeout: Option<Duration>,
}

impl<'a> Process<'a> {
    pub fn new(image: &'a Image, limits: Limits, host: HostContext) -> Self {
        Self {
            image,
            engine: image.engine(),
            heap: Heap::new(limits.heap_size),
            limits,
            host,
            sim_config: None,
            last_sim_report: None,
            external_actors: HashMap::new(),
            scheduler_workers: 1,
            actor_call_timeout: None,
        }
    }

    pub fn set_actor_call_timeout(&mut self, timeout: Duration) {
        self.actor_call_timeout = Some(timeout);
    }

    pub fn set_engine(&mut self, engine: Engine) -> Result<(), EngineError> {
        self.image.prepare_engine(engine)?;
        self.engine = engine;
        Ok(())
    }

    pub fn set_engine_eager(&mut self, engine: Engine) -> Result<(), EngineError> {
        self.image.prepare_engine_eager(engine)?;
        self.engine = engine;
        Ok(())
    }

    pub fn set_scheduler_workers(&mut self, workers: usize) {
        let max_workers = mo_def::limits::MO_LIMIT_SCHEDULER_WORKERS_MAX as usize;
        self.scheduler_workers = workers.clamp(1, max_workers);
    }

    #[must_use]
    pub fn scheduler_workers(&self) -> usize {
        self.scheduler_workers
    }

    pub fn set_external_actor(&mut self, service_idx: u32, backend: Arc<dyn ActorBackend>) {
        self.external_actors.insert(service_idx, backend);
    }

    pub fn set_sim_config(&mut self, config: Option<SimConfig>) {
        self.sim_config = config;
        self.last_sim_report = None;
    }

    pub fn take_sim_report(&mut self) -> Option<SimReport> {
        self.last_sim_report.take()
    }

    #[must_use]
    pub fn heap(&self) -> &Heap {
        &self.heap
    }

    #[must_use]
    pub fn host(&self) -> &HostContext {
        &self.host
    }

    pub fn host_mut(&mut self) -> &mut HostContext {
        &mut self.host
    }

    #[must_use]
    pub fn image(&self) -> &'a Image {
        self.image
    }

    #[must_use]
    pub fn limits(&self) -> Limits {
        self.limits
    }

    #[must_use]
    pub fn memory_used(&self) -> usize {
        self.heap.budget().used()
    }

    #[must_use]
    pub fn memory_peak(&self) -> usize {
        self.heap.budget().peak()
    }

    pub fn call_with_budget(
        &mut self,
        fn_idx: u32,
        args: Vec<Value>,
        max_steps: u64,
    ) -> (Outcome, u64) {
        self.call_inner_counted(fn_idx, args, Some(max_steps))
    }

    pub fn call_main(&mut self, main_fn: u32) -> Outcome {
        self.call_main_inner(main_fn, None)
    }

    pub fn call_main_bounded(&mut self, main_fn: u32, max_steps: u64) -> Outcome {
        self.call_main_inner(main_fn, Some(max_steps))
    }

    pub fn make_external_actor(
        &self,
        ty: u32,
        service_idx: u32,
        backend: Arc<dyn ActorBackend>,
    ) -> Result<Value, String> {
        actor_bridge::make_external_actor_capability(&self.heap, ty, service_idx, backend)
    }

    pub fn make_real_capability(&mut self, ty: u32) -> Result<Value, mo_host::HostError> {
        if self.image.file.types.get(ty).capability == Some(Capability::Processes) {
            return scheduler::make_real_processes_capability(&self.heap, ty).map_err(|_| {
                HostError::OutOfMemory {
                    value_bytes_limit: false,
                }
            });
        }
        self.host
            .make_real_capability(&self.heap, &self.image.file.types, ty)
    }

    fn main_entry_args(&mut self, main_fn: u32) -> Result<Vec<Value>, Box<Outcome>> {
        let fn_def = &self.image.file.functions[main_fn as usize];
        let replaying = self.host.trace_player().is_some();
        let mut caps_by_kind: HashMap<u32, Value> = HashMap::new();
        let mut args = Vec::with_capacity(fn_def.parameters.len());
        for (param_idx, p) in fn_def.parameters.iter().enumerate() {
            let cap_kind = self.image.file.types.get(p.ty).capability;
            let cap_val = if cap_kind == Some(Capability::Simulation) {
                if replaying {
                    match self.heap.alloc_capability(
                        Capability::Simulation,
                        p.ty,
                        std::rc::Rc::new(mo_host::ReplayHandleCap { id: 0 }),
                    ) {
                        Ok(v) => v,
                        Err(e) => {
                            return Err(Box::new(Outcome::Stopped(host_error_to_defect(
                                e.into(),
                                self.limits.heap_size,
                            ))));
                        }
                    }
                } else {
                    let Some(svc_idx) = actor_bridge::find_actor_service_for_param(
                        &self.image.file,
                        main_fn,
                        param_idx as u32,
                    ) else {
                        return Err(Box::new(Outcome::Stopped(Defect {
                            reason: "unknown actor parameter in main".to_string(),
                            limit_name: None,
                            limit: 0,
                            detail: None,
                            frames: Vec::new(),
                            variables: Vec::new(),
                            variables_unavailable: false,
                        })));
                    };
                    let actor_res = if let Some(backend) = self.external_actors.get(&svc_idx) {
                        actor_bridge::make_external_actor_capability(
                            &self.heap,
                            p.ty,
                            svc_idx,
                            Arc::clone(backend),
                        )
                    } else {
                        Err("durable actor requires mo serve".to_string())
                    };
                    match actor_res {
                        Ok(v) => v,
                        Err(reason) => {
                            return Err(Box::new(Outcome::Stopped(Defect {
                                reason,
                                limit_name: None,
                                limit: 0,
                                detail: None,
                                frames: Vec::new(),
                                variables: Vec::new(),
                                variables_unavailable: false,
                            })));
                        }
                    }
                }
            } else if let Some(existing) = caps_by_kind.get(&p.ty) {
                existing.clone()
            } else {
                match self.make_real_capability(p.ty) {
                    Ok(v) => {
                        caps_by_kind.insert(p.ty, v.clone());
                        v
                    }
                    Err(e) => {
                        return Err(Box::new(Outcome::Stopped(host_error_to_defect(
                            e,
                            self.limits.heap_size,
                        ))));
                    }
                }
            };
            args.push(cap_val);
        }
        Ok(args)
    }

    fn call_main_inner(&mut self, main_fn: u32, max_steps: Option<u64>) -> Outcome {
        match self.main_entry_args(main_fn) {
            Ok(args) => self.call_inner(main_fn, args, max_steps),
            Err(outcome) => *outcome,
        }
    }

    pub fn call_main_counted(&mut self, main_fn: u32, max_steps: Option<u64>) -> (Outcome, u64) {
        match self.main_entry_args(main_fn) {
            Ok(args) => self.call_inner_counted(main_fn, args, max_steps),
            Err(outcome) => (*outcome, 0),
        }
    }

    pub fn call_main_controlled(
        &mut self,
        main_fn: u32,
        keep_running: Option<&mut dyn FnMut() -> bool>,
    ) -> ControlledOutcome {
        match self.main_entry_args(main_fn) {
            Ok(args) => self.call_controlled(main_fn, args, keep_running, None),
            Err(outcome) => match *outcome {
                Outcome::Returned(v) => ControlledOutcome::Returned(v),
                Outcome::Failed(d) => ControlledOutcome::Failed(d),
                Outcome::Stopped(d) => ControlledOutcome::Stopped(d),
            },
        }
    }

    pub fn run_main_upgradable(
        cfg: UpgradableMainConfig,
        host: &mut HostContext,
        upgrade_rx: CodeUpgradeReceiver,
        keep_running: Option<&mut dyn FnMut() -> bool>,
    ) -> ControlledOutcome {
        let root_heap = Heap::new(cfg.limits.heap_size);
        let (stack, stack_bytes) = match build_main_entry_stack(
            &cfg.image,
            cfg.main_fn,
            &cfg.actors_by_name,
            &cfg.external_actors,
            &root_heap,
            host,
            cfg.limits,
        ) {
            Ok(built) => built,
            Err(defect) => return ControlledOutcome::Stopped(*defect),
        };
        let code_server = code_server::CodeServer::new_upgradable(
            cfg.image,
            cfg.main_fn,
            cfg.actors_by_name,
            cfg.external_actors,
        );
        let (outcome, _) = scheduler::run_root_upgradable(scheduler::RunRootUpgradableRequest {
            code_server,
            root_heap,
            host,
            limits: cfg.limits,
            stack,
            stack_bytes,
            keep_running,
            upgrade_rx,
            scheduler_workers: cfg.scheduler_workers.max(1),
            actor_call_timeout: cfg.actor_call_timeout,
        });
        outcome
    }

    pub fn call(&mut self, fn_idx: u32, args: Vec<Value>) -> Outcome {
        self.call_inner(fn_idx, args, None)
    }

    pub fn call_bounded(&mut self, fn_idx: u32, args: Vec<Value>, max_steps: u64) -> Outcome {
        self.call_inner(fn_idx, args, Some(max_steps))
    }

    pub fn call_controlled(
        &mut self,
        fn_idx: u32,
        args: Vec<Value>,
        keep_running: Option<&mut dyn FnMut() -> bool>,
        observer: Option<&mut CallObserver>,
    ) -> ControlledOutcome {
        self.call_controlled_inner(fn_idx, args, keep_running, observer, None)
            .0
    }

    pub fn call_controlled_counted(
        &mut self,
        fn_idx: u32,
        args: Vec<Value>,
        keep_running: Option<&mut dyn FnMut() -> bool>,
    ) -> (ControlledOutcome, u64) {
        self.call_controlled_inner(fn_idx, args, keep_running, None, None)
    }

    fn call_controlled_inner(
        &mut self,
        fn_idx: u32,
        args: Vec<Value>,
        mut keep_running: Option<&mut dyn FnMut() -> bool>,
        mut observer: Option<&mut CallObserver>,
        work_remaining: Option<u64>,
    ) -> (ControlledOutcome, u64) {
        if let Some(ref mut keep) = keep_running
            && !keep()
        {
            if let Some(ref mut obs) = observer {
                obs.pending.clear();
            }
            return (ControlledOutcome::Cancelled, 0);
        }
        let fn_def = &self.image.file.functions[fn_idx as usize];
        let bytes = frame_size_bytes(fn_def.register_types.len());
        if self.limits.call_depth < 1 {
            if let Some(ref mut obs) = observer {
                obs.pending.clear();
            }
            return (
                ControlledOutcome::Stopped(Defect {
                    reason: "out of stack".to_string(),
                    limit_name: Some("--max-depth"),
                    limit: self.limits.call_depth as usize,
                    detail: None,
                    frames: Vec::new(),
                    variables: Vec::new(),
                    variables_unavailable: false,
                }),
                0,
            );
        }
        if bytes > self.limits.stack_size {
            if let Some(ref mut obs) = observer {
                obs.pending.clear();
            }
            return (
                ControlledOutcome::Stopped(Defect {
                    reason: "out of stack".to_string(),
                    limit_name: Some("--max-stack"),
                    limit: self.limits.stack_size,
                    detail: None,
                    frames: Vec::new(),
                    variables: Vec::new(),
                    variables_unavailable: false,
                }),
                0,
            );
        }

        if let Some(ref cell) = self.image.trace {
            let mut tr = cell.borrow_mut();
            if let Some(ref mut entered) = tr.entered
                && let Some(slot) = entered.get_mut(fn_idx as usize)
            {
                *slot = true;
            }
        }

        let stack = VmStack::with_initial_frame(&self.image.file, fn_idx, args, bytes);
        let stack_bytes = bytes;

        let (outcome, steps, sim_report) = scheduler::run_root(scheduler::RunRootRequest {
            image: self.image,
            engine: self.engine,
            root_heap: &self.heap,
            host: &mut self.host,
            limits: self.limits,
            stack,
            stack_bytes,
            work_remaining,
            keep_running,
            observer: observer.as_deref_mut(),
            sim_config: self.sim_config.clone(),
            scheduler_workers: self.scheduler_workers,
            actor_call_timeout: self.actor_call_timeout,
        });
        self.last_sim_report = sim_report;
        if let Some(obs) = observer {
            obs.pending.clear();
        }
        (outcome, steps)
    }

    fn call_inner(
        &mut self,
        fn_idx: u32,
        args: Vec<Value>,
        work_remaining: Option<u64>,
    ) -> Outcome {
        self.call_inner_counted(fn_idx, args, work_remaining).0
    }

    fn call_inner_counted(
        &mut self,
        fn_idx: u32,
        args: Vec<Value>,
        work_remaining: Option<u64>,
    ) -> (Outcome, u64) {
        let (controlled, steps) =
            self.call_controlled_inner(fn_idx, args, None, None, work_remaining);
        let outcome = match controlled {
            ControlledOutcome::Returned(value) => Outcome::Returned(value),
            ControlledOutcome::Failed(defect) => Outcome::Failed(defect),
            ControlledOutcome::Stopped(defect) => Outcome::Stopped(defect),
            ControlledOutcome::Cancelled => unreachable!(),
        };
        (outcome, steps)
    }

    pub fn call_to_step(
        &mut self,
        fn_idx: u32,
        args: Vec<Value>,
        target_step: u64,
        inspect_target: Option<(&str, Option<&str>)>,
    ) -> (
        Outcome,
        u64,
        Option<rewind::StepSnapshot>,
        Option<rewind::InspectedValue>,
    ) {
        self.rewind_legacy(
            rewind::RewindEntry::Call(fn_idx, args),
            target_step,
            inspect_target,
        )
    }

    pub fn call_main_to_step(
        &mut self,
        main_fn: u32,
        target_step: u64,
        inspect_target: Option<(&str, Option<&str>)>,
    ) -> (
        Outcome,
        u64,
        Option<rewind::StepSnapshot>,
        Option<rewind::InspectedValue>,
    ) {
        self.rewind_legacy(
            rewind::RewindEntry::Main(main_fn),
            target_step,
            inspect_target,
        )
    }

    fn rewind_legacy(
        &mut self,
        entry: rewind::RewindEntry<'_>,
        target: u64,
        inspect: Option<(&str, Option<&str>)>,
    ) -> (
        Outcome,
        u64,
        Option<rewind::StepSnapshot>,
        Option<rewind::InspectedValue>,
    ) {
        let seek = self.rewind_to(entry, target, target.saturating_add(1), inspect);
        (seek.outcome, seek.step, seek.snapshot, seek.inspected)
    }

    pub fn rewind_to(
        &mut self,
        entry: rewind::RewindEntry<'_>,
        target: u64,
        limit: u64,
        inspect: Option<(&str, Option<&str>)>,
    ) -> rewind::RewindRun {
        use rewind::{RewindEntry, RewindRun, VmCheckpoint};
        let failed = |outcome| RewindRun {
            outcome,
            step: 0,
            snapshot: None,
            inspected: None,
            value: None,
            checkpoint: None,
        };
        let stop = |reason: &str| {
            failed(Outcome::Stopped(Defect {
                reason: reason.to_string(),
                limit_name: None,
                limit: 0,
                detail: None,
                frames: Vec::new(),
                variables: Vec::new(),
                variables_unavailable: false,
            }))
        };
        let entry = match entry {
            RewindEntry::Main(function) => {
                if self.image.file.functions.get(function as usize).is_none() {
                    return stop("invalid rewind entry function");
                }
                match self.main_entry_args(function) {
                    Ok(args) => RewindEntry::Call(function, args),
                    Err(outcome) => return failed(*outcome),
                }
            }
            other => other,
        };
        let (fn_idx, mut stack, mut stack_bytes, steps_done) = match entry {
            RewindEntry::Checkpoint(previous) => {
                if previous.checksum != self.image.file.program_checksum
                    || previous.step > target
                    || self
                        .host
                        .trace_player()
                        .is_none_or(|player| !player.seek(previous.cursor))
                {
                    return stop("invalid rewind checkpoint");
                }
                (
                    previous.entry_fn,
                    VmCheckpoint::clone_stack(&previous.stack),
                    previous.stack_bytes,
                    previous.step,
                )
            }
            RewindEntry::Call(function, args) => {
                let Some(f) = self.image.file.functions.get(function as usize) else {
                    return stop("invalid rewind entry function");
                };
                let bytes = frame_size_bytes(f.register_types.len());
                if self.limits.call_depth == 0 || bytes > self.limits.stack_size {
                    return stop("out of stack");
                }
                (
                    function,
                    VmStack::with_initial_frame(&self.image.file, function, args, bytes),
                    bytes,
                    0,
                )
            }
            RewindEntry::Main(_) => return stop("invalid rewind entry function"),
        };
        if steps_done == 0
            && (self
                .host
                .trace_player()
                .is_some_and(|p| p.has_process_wakes())
                || scheduler::image_uses_processes(&self.image.file))
        {
            return scheduler::run_rewind(scheduler::RunRewindRequest {
                image: self.image,
                root_heap: &self.heap,
                host: &mut self.host,
                limits: self.limits,
                fn_idx,
                stack,
                stack_bytes,
                target_step: target,
                limit,
                inspect,
            });
        }
        let inspect_target =
            inspect.map(|(name, path)| (name.to_string(), path.map(str::to_string)));
        let mut ctx = ExecCtx {
            #[cfg(feature = "jit")]
            native: None,
            file: &self.image.file,
            decoded: &self.image.decoded,
            constants: &self.image.constants,
            captureless: &self.image.captureless_closures,
            globals: Globals::ReadOnly(&self.image.globals),
            heap: &self.heap,
            host: &mut self.host,
            limits: self.limits,
            stack: &mut stack,
            stack_bytes: &mut stack_bytes,
            work_remaining: Some(limit.saturating_sub(steps_done)),
            reductions_left: None,
            can_suspend: false,
            offload_blocking_io: false,
            offload_sim_calls: false,
            keep_running: None,
            trace: None,
            observer: None,
            pause_at_step: Some(target),
            steps_done,
            captured: None,
            inspect_target,
            inspected: None,
        };
        let controlled = ctx.run_controlled();
        let step = ctx.steps_done;
        let inspected = ctx.inspected.take();
        let value = inspect.and_then(|(name, _)| ctx.capture_local(name));
        let cursor = ctx
            .host
            .trace_player()
            .map_or(0, |player| player.events_consumed());
        if let Some(mut snapshot) = ctx.captured.take() {
            snapshot.host_events_consumed = cursor;
            let checkpoint = ctx
                .host
                .trace_player()
                .filter(|_| {
                    !ctx.stack
                        .regs
                        .iter()
                        .any(actor_bridge::is_in_memory_simulation)
                })
                .map(|_| VmCheckpoint {
                    stack: VmCheckpoint::clone_stack(ctx.stack),
                    stack_bytes: *ctx.stack_bytes,
                    step,
                    cursor,
                    entry_fn: fn_idx,
                    checksum: self.image.file.program_checksum,
                });
            return RewindRun {
                outcome: Outcome::Returned(Value::Unit),
                step,
                snapshot: Some(snapshot),
                inspected,
                value,
                checkpoint,
            };
        }
        let outcome = match controlled {
            ControlledOutcome::Returned(v) => Outcome::Returned(v),
            ControlledOutcome::Failed(d) => Outcome::Failed(d),
            ControlledOutcome::Stopped(d) => Outcome::Stopped(d),
            ControlledOutcome::Cancelled => Outcome::Stopped(ctx.build_defect(
                "out of work: instruction budget exhausted".to_string(),
                None,
                0,
                None,
            )),
        };
        let mut snapshot = match &outcome {
            Outcome::Failed(defect) => rewind::snapshot_from_defect(
                &self.image.file,
                step,
                defect,
                format!("failed: {}", defect.reason),
            ),
            Outcome::Stopped(defect) => rewind::snapshot_from_defect(
                &self.image.file,
                step,
                defect,
                format!("stopped: {}", defect.reason),
            ),
            Outcome::Returned(_) => rewind::StepSnapshot {
                step,
                function_idx: fn_idx,
                function_name: self.image.file.function_name(fn_idx).to_string(),
                pc: 0,
                span: None,
                frames: Vec::new(),
                locals: Vec::new(),
                host_events_consumed: cursor,
                finished: true,
                outcome: Some("returned".to_string()),
            },
        };
        snapshot.host_events_consumed = cursor;
        RewindRun {
            outcome,
            step,
            snapshot: Some(snapshot),
            inspected,
            value,
            checkpoint: None,
        }
    }
}

fn host_error_to_defect(err: HostError, heap_limit: usize) -> Defect {
    match err {
        HostError::Bug { reason, detail } => Defect {
            reason: reason.to_string(),
            limit_name: None,
            limit: 0,
            detail,
            frames: Vec::new(),
            variables: Vec::new(),
            variables_unavailable: false,
        },
        HostError::Internal { reason } => Defect {
            reason: reason.to_string(),
            limit_name: None,
            limit: 0,
            detail: None,
            frames: Vec::new(),
            variables: Vec::new(),
            variables_unavailable: false,
        },
        HostError::OutOfMemory { value_bytes_limit } => Defect {
            reason: if value_bytes_limit {
                "running out of memory: MO_LIMIT_VALUE_BYTES".to_string()
            } else {
                "running out of memory".to_string()
            },
            limit_name: if value_bytes_limit {
                None
            } else {
                Some("--max-heap")
            },
            limit: if value_bytes_limit { 0 } else { heap_limit },
            detail: None,
            frames: Vec::new(),
            variables: Vec::new(),
            variables_unavailable: false,
        },
        HostError::UnimplementedCapability(cap) => Defect {
            reason: format!("unimplemented capability: {}", cap.name()),
            limit_name: None,
            limit: 0,
            detail: None,
            frames: Vec::new(),
            variables: Vec::new(),
            variables_unavailable: false,
        },
    }
}

pub(crate) enum Globals<'a> {
    ReadOnly(&'a [Option<Value>]),
    Mutable(&'a mut [Option<Value>]),
}

impl Globals<'_> {
    fn as_slice(&self) -> &[Option<Value>] {
        match self {
            Globals::ReadOnly(s) => s,
            Globals::Mutable(s) => s,
        }
    }

    fn get(&self, idx: usize) -> Option<&Value> {
        self.as_slice().get(idx).and_then(|v| v.as_ref())
    }

    fn set(&mut self, idx: usize, val: Value) {
        match self {
            Globals::Mutable(s) => s[idx] = Some(val),
            Globals::ReadOnly(_) => unreachable!("SET_GLOBAL outside init function"),
        }
    }
}

pub(crate) struct ExecCtx<'a, 'k, 'f> {
    #[cfg(feature = "jit")]
    pub(crate) native: Option<&'a mo_jit::CompiledJitImage>,
    pub(crate) file: &'a BytecodeFile,
    pub(crate) decoded: &'a DecodedCache,
    pub(crate) constants: &'a [Value],
    pub(crate) captureless: &'a HashMap<u32, Value>,
    pub(crate) globals: Globals<'a>,
    pub(crate) heap: &'a Heap,
    pub(crate) host: &'a mut HostContext,
    pub(crate) limits: Limits,
    pub(crate) stack: &'a mut VmStack,
    pub(crate) stack_bytes: &'a mut usize,
    pub(crate) work_remaining: Option<u64>,
    pub(crate) reductions_left: Option<u64>,
    pub(crate) can_suspend: bool,
    pub(crate) offload_blocking_io: bool,
    pub(crate) offload_sim_calls: bool,
    pub(crate) keep_running: Option<&'k mut (dyn FnMut() -> bool + 'f)>,
    pub(crate) trace: Option<&'a RefCell<VmTrace>>,
    pub(crate) observer: Option<&'a mut CallObserver>,
    pub(crate) pause_at_step: Option<u64>,
    pub(crate) steps_done: u64,
    pub(crate) captured: Option<rewind::StepSnapshot>,
    pub(crate) inspect_target: Option<(String, Option<String>)>,
    pub(crate) inspected: Option<rewind::InspectedValue>,
}

impl ExecCtx<'_, '_, '_> {
    fn build_defect(
        &self,
        reason: String,
        limit_name: Option<&'static str>,
        limit: usize,
        detail: Option<String>,
    ) -> Defect {
        build_defect_from_stack(self.file, self.stack, reason, limit_name, limit, detail)
    }

    pub(crate) fn stop(
        &self,
        reason: impl Into<String>,
        limit_name: Option<&'static str>,
        limit: usize,
        detail: Option<String>,
    ) -> StepOutcome {
        StepOutcome::Done(ControlledOutcome::Stopped(self.build_defect(
            reason.into(),
            limit_name,
            limit,
            detail,
        )))
    }

    fn fail(&self, detail: String) -> StepOutcome {
        StepOutcome::Done(ControlledOutcome::Failed(self.build_defect(
            "failed assertion".to_string(),
            None,
            0,
            Some(detail),
        )))
    }

    pub(crate) fn oom(&self) -> StepOutcome {
        self.stop(
            "running out of memory",
            Some("--max-heap"),
            self.limits.heap_size,
            None,
        )
    }

    fn host_error_step(&self, err: HostError) -> StepOutcome {
        match err {
            HostError::OutOfMemory {
                value_bytes_limit: true,
            } => self.stop("running out of memory: MO_LIMIT_VALUE_BYTES", None, 0, None),
            HostError::OutOfMemory {
                value_bytes_limit: false,
            } => self.oom(),
            HostError::Bug { reason, detail } => self.stop(reason, None, 0, detail),
            HostError::Internal { reason } => self.stop(reason, None, 0, None),
            HostError::UnimplementedCapability(cap) => self.stop(
                format!("unimplemented capability: {}", cap.name()),
                None,
                0,
                None,
            ),
        }
    }

    #[inline]
    #[expect(
        clippy::expect_used,
        reason = "execution loop maintains at least one active call frame"
    )]
    pub(crate) fn cur_frame(&self) -> &Frame {
        self.stack.frames.last().expect("active call frame")
    }

    #[inline]
    #[expect(
        clippy::expect_used,
        reason = "execution loop maintains at least one active call frame"
    )]
    pub(crate) fn cur_frame_mut(&mut self) -> &mut Frame {
        self.stack.frames.last_mut().expect("active call frame")
    }

    #[inline]
    #[expect(
        clippy::expect_used,
        reason = "execution loop maintains at least one active call frame"
    )]
    pub(crate) fn pop_frame(&mut self) -> Frame {
        self.stack.frames.pop().expect("active call frame")
    }

    #[inline]
    fn write_value_reg(&mut self, reg: usize, value: Value) {
        let idx = self.cur_frame().base + reg;
        self.stack.regs[idx] = value;
        self.stack.states[idx] = RegState::Value;
    }

    #[inline]
    fn write_reg(&mut self, reg: usize, value: Value, borrowed: bool) {
        let (fn_idx, base) = {
            let f = self.cur_frame();
            (f.function, f.base)
        };
        let fn_def = &self.file.functions[fn_idx as usize];
        let is_ref = self.file.types.is_reference(fn_def.register_types[reg]);
        let idx = base + reg;
        self.stack.regs[idx] = value;
        self.stack.states[idx] = if is_ref {
            if borrowed {
                RegState::Borrowed
            } else {
                RegState::Owned
            }
        } else {
            RegState::Value
        };
    }

    #[inline]
    fn consume_reg(&mut self, reg: usize) -> Value {
        let (fn_idx, base) = {
            let f = self.cur_frame();
            (f.function, f.base)
        };
        let fn_def = &self.file.functions[fn_idx as usize];
        let is_ref = self.file.types.is_reference(fn_def.register_types[reg]);
        let idx = base + reg;
        if is_ref {
            self.stack.states[idx] = RegState::Moved;
            std::mem::replace(&mut self.stack.regs[idx], Value::Unit)
        } else {
            self.stack.regs[idx].clone()
        }
    }

    #[inline]
    fn read_reg(&self, reg: usize) -> &Value {
        let idx = self.cur_frame().base + reg;
        &self.stack.regs[idx]
    }

    fn finish_return(&mut self, ret_val: Value) -> Option<ControlledOutcome> {
        let done = self.pop_frame();
        self.stack.regs.truncate(done.base);
        self.stack.states.truncate(done.base);
        *self.stack_bytes -= done.frame_bytes;
        if let Some(ref mut obs) = self.observer {
            while obs
                .pending
                .last()
                .is_some_and(|(depth, _)| *depth == self.stack.frames.len())
            {
                if let Some((_, pending_args)) = obs.pending.pop()
                    && obs.calls.len() < VM_OBSERVED_CALLS
                {
                    obs.calls.push(ObservedCall {
                        arguments: pending_args,
                        result: ret_val.clone(),
                    });
                }
            }
        }
        if self.stack.frames.is_empty() {
            return Some(ControlledOutcome::Returned(ret_val));
        }
        self.write_reg(done.destination as usize, ret_val, false);
        self.cur_frame_mut().pc = done.resume_pc;
        None
    }

    pub(crate) fn run_step(&mut self) -> StepOutcome {
        #[cfg(feature = "jit")]
        if let Some(jit) = self.native
            && self.trace.is_none()
            && self.observer.is_none()
            && self.pause_at_step.is_none()
            && !self.host.has_trace_mode()
        {
            return self.run_loop_jit(jit);
        }
        if self.trace.is_none()
            && self.observer.is_none()
            && self.pause_at_step.is_none()
            && self.keep_running.is_none()
            && !self.host.has_trace_mode()
        {
            self.run_loop_fast()
        } else {
            loop {
                if let Some(out) = self.step_one_slow() {
                    return out;
                }
            }
        }
    }

    pub(crate) fn run_controlled(&mut self) -> ControlledOutcome {
        match self.run_step() {
            StepOutcome::Done(outcome) => outcome,
            StepOutcome::Yielded
            | StepOutcome::ProcessOp(_)
            | StepOutcome::ClockSleep(_)
            | StepOutcome::BlockingIo(_)
            | StepOutcome::SimCall(_) => ControlledOutcome::Stopped(self.build_defect(
                "process operations require a running process scheduler".to_string(),
                None,
                0,
                None,
            )),
        }
    }

    #[inline]
    fn move_register(&mut self, base: usize, to: u32, from: u32) {
        let src = from as usize;
        let borrowed = self.stack.states[base + src] == RegState::Borrowed;
        let val = if borrowed {
            self.read_reg(src).clone()
        } else {
            self.consume_reg(src)
        };
        self.write_reg(to as usize, val, borrowed);
    }

    pub(crate) fn step_one_slow(&mut self) -> Option<StepOutcome> {
        if let Some(ref mut keep) = self.keep_running
            && !keep()
        {
            return Some(StepOutcome::Done(ControlledOutcome::Cancelled));
        }
        if self.pause_at_step == Some(self.steps_done) {
            let snap = self.capture_snapshot(self.steps_done, false, None);
            self.inspected = self.capture_inspect();
            self.captured = Some(snap);
            return Some(StepOutcome::Done(ControlledOutcome::Cancelled));
        }
        if let Some(ref mut rem) = self.work_remaining {
            if *rem == 0 {
                return Some(StepOutcome::Done(ControlledOutcome::Cancelled));
            }
            *rem -= 1;
        }
        if let Some(ref mut red) = self.reductions_left {
            if *red == 0 {
                if let Some(ref mut rem) = self.work_remaining {
                    *rem += 1;
                }
                return Some(StepOutcome::Yielded);
            }
            *red -= 1;
        }
        self.steps_done += 1;
        if let Some(cell) = self.trace {
            let exceeded = {
                let mut tr = cell.borrow_mut();
                let prev = tr.steps;
                tr.steps = tr.steps.saturating_add(1);
                if prev < tr.limit
                    && let Some(coverage) = &tr.coverage
                {
                    let frame = self.cur_frame();
                    coverage.instruction(frame.function, frame.pc);
                }
                prev >= tr.limit
            };
            if exceeded {
                return Some(self.stop("internal error: step limit reached", None, 0, None));
            }
        }
        let (fn_idx, pc, base) = {
            let f = self.cur_frame();
            (f.function, f.pc, f.base)
        };
        let fn_def = &self.file.functions[fn_idx as usize];
        let code = &fn_def.code;
        let program = self.decoded.get(self.file, fn_idx as usize);
        let decoded = program.instruction(pc);
        let op = decoded.op;
        let var_count = decoded.variable;
        let fixed = decoded.fixed;
        let a = if let Some(inline) = &decoded.inline {
            &inline[..fixed]
        } else {
            &code[pc as usize + 1..]
        };
        let next_pc = decoded.next_pc;

        match op {
            Opcode::AddInt => {
                let x = self.read_reg(a[1] as usize).as_int();
                let y = self.read_reg(a[2] as usize).as_int();
                let Some(v) = x.checked_add(y) else {
                    return Some(self.stop("overflow: Int", None, 0, None));
                };
                self.write_value_reg(a[0] as usize, Value::Int(v));
            }
            Opcode::SubInt => {
                let x = self.read_reg(a[1] as usize).as_int();
                let y = self.read_reg(a[2] as usize).as_int();
                let Some(v) = x.checked_sub(y) else {
                    return Some(self.stop("overflow: Int", None, 0, None));
                };
                self.write_value_reg(a[0] as usize, Value::Int(v));
            }
            Opcode::MulInt => {
                let x = self.read_reg(a[1] as usize).as_int();
                let y = self.read_reg(a[2] as usize).as_int();
                let Some(v) = x.checked_mul(y) else {
                    return Some(self.stop("overflow: Int", None, 0, None));
                };
                self.write_value_reg(a[0] as usize, Value::Int(v));
            }
            Opcode::DivInt => {
                let x = self.read_reg(a[1] as usize).as_int();
                let y = self.read_reg(a[2] as usize).as_int();
                if y == 0 {
                    return Some(self.stop("dividing by zero", None, 0, None));
                }
                let Some(v) = x.checked_div(y) else {
                    return Some(self.stop("overflow: Int", None, 0, None));
                };
                self.write_value_reg(a[0] as usize, Value::Int(v));
            }
            Opcode::RemInt => {
                let x = self.read_reg(a[1] as usize).as_int();
                let y = self.read_reg(a[2] as usize).as_int();
                if y == 0 {
                    return Some(self.stop("dividing by zero", None, 0, None));
                }
                let v = if x == i64::MIN && y == -1 { 0 } else { x % y };
                self.write_value_reg(a[0] as usize, Value::Int(v));
            }
            Opcode::NegInt => {
                let x = self.read_reg(a[1] as usize).as_int();
                let Some(v) = x.checked_neg() else {
                    return Some(self.stop("overflow: Int", None, 0, None));
                };
                self.write_value_reg(a[0] as usize, Value::Int(v));
            }
            Opcode::EqInt => {
                let x = self.read_reg(a[1] as usize).as_int();
                let y = self.read_reg(a[2] as usize).as_int();
                self.write_value_reg(a[0] as usize, Value::Bool(x == y));
            }
            Opcode::LtInt => {
                let x = self.read_reg(a[1] as usize).as_int();
                let y = self.read_reg(a[2] as usize).as_int();
                self.write_value_reg(a[0] as usize, Value::Bool(x < y));
            }
            Opcode::LeInt => {
                let x = self.read_reg(a[1] as usize).as_int();
                let y = self.read_reg(a[2] as usize).as_int();
                self.write_value_reg(a[0] as usize, Value::Bool(x <= y));
            }
            Opcode::Not => {
                let x = self.read_reg(a[1] as usize).as_bool();
                self.write_value_reg(a[0] as usize, Value::Bool(!x));
            }
            Opcode::EqBool => {
                let x = self.read_reg(a[1] as usize).as_bool();
                let y = self.read_reg(a[2] as usize).as_bool();
                self.write_value_reg(a[0] as usize, Value::Bool(x == y));
            }
            Opcode::LtBool => {
                let x = self.read_reg(a[1] as usize).as_bool();
                let y = self.read_reg(a[2] as usize).as_bool();
                self.write_value_reg(a[0] as usize, Value::Bool(!x & y));
            }
            Opcode::LeBool => {
                let x = self.read_reg(a[1] as usize).as_bool();
                let y = self.read_reg(a[2] as usize).as_bool();
                self.write_value_reg(a[0] as usize, Value::Bool(x <= y));
            }
            Opcode::EqByte => {
                let x = self.read_reg(a[1] as usize).as_byte();
                let y = self.read_reg(a[2] as usize).as_byte();
                self.write_value_reg(a[0] as usize, Value::Bool(x == y));
            }
            Opcode::LtByte => {
                let x = self.read_reg(a[1] as usize).as_byte();
                let y = self.read_reg(a[2] as usize).as_byte();
                self.write_value_reg(a[0] as usize, Value::Bool(x < y));
            }
            Opcode::LeByte => {
                let x = self.read_reg(a[1] as usize).as_byte();
                let y = self.read_reg(a[2] as usize).as_byte();
                self.write_value_reg(a[0] as usize, Value::Bool(x <= y));
            }
            Opcode::EqChoice => {
                let x = self.read_reg(a[1] as usize).as_tag();
                let y = self.read_reg(a[2] as usize).as_tag();
                self.write_value_reg(a[0] as usize, Value::Bool(x == y));
            }
            Opcode::LtChoice => {
                let x = self.read_reg(a[1] as usize).as_tag();
                let y = self.read_reg(a[2] as usize).as_tag();
                self.write_value_reg(a[0] as usize, Value::Bool(x < y));
            }
            Opcode::LeChoice => {
                let x = self.read_reg(a[1] as usize).as_tag();
                let y = self.read_reg(a[2] as usize).as_tag();
                self.write_value_reg(a[0] as usize, Value::Bool(x <= y));
            }
            Opcode::AddFloat => {
                let x = self.read_reg(a[1] as usize).as_float();
                let y = self.read_reg(a[2] as usize).as_float();
                self.write_value_reg(a[0] as usize, Value::Float(x + y));
            }
            Opcode::SubFloat => {
                let x = self.read_reg(a[1] as usize).as_float();
                let y = self.read_reg(a[2] as usize).as_float();
                self.write_value_reg(a[0] as usize, Value::Float(x - y));
            }
            Opcode::MulFloat => {
                let x = self.read_reg(a[1] as usize).as_float();
                let y = self.read_reg(a[2] as usize).as_float();
                self.write_value_reg(a[0] as usize, Value::Float(x * y));
            }
            Opcode::DivFloat => {
                let x = self.read_reg(a[1] as usize).as_float();
                let y = self.read_reg(a[2] as usize).as_float();
                self.write_value_reg(a[0] as usize, Value::Float(x / y));
            }
            Opcode::NegFloat => {
                let x = self.read_reg(a[1] as usize).as_float();
                self.write_value_reg(a[0] as usize, Value::Float(-x));
            }
            Opcode::EqFloat => {
                let x = self.read_reg(a[1] as usize).as_float();
                let y = self.read_reg(a[2] as usize).as_float();
                self.write_value_reg(a[0] as usize, Value::Bool(x == y));
            }
            Opcode::LtFloat => {
                let x = self.read_reg(a[1] as usize).as_float();
                let y = self.read_reg(a[2] as usize).as_float();
                self.write_value_reg(a[0] as usize, Value::Bool(x < y));
            }
            Opcode::LeFloat => {
                let x = self.read_reg(a[1] as usize).as_float();
                let y = self.read_reg(a[2] as usize).as_float();
                self.write_value_reg(a[0] as usize, Value::Bool(x <= y));
            }
            Opcode::AddDecimal
            | Opcode::SubDecimal
            | Opcode::MulDecimal
            | Opcode::DivDecimal
            | Opcode::RemDecimal
            | Opcode::NegDecimal
            | Opcode::RemFloat
            | Opcode::NegDuration
            | Opcode::AddDuration
            | Opcode::SubDuration
            | Opcode::ScaleDuration
            | Opcode::AddTime
            | Opcode::SubTime
            | Opcode::DiffTime
            | Opcode::EqDecimal
            | Opcode::EqChar
            | Opcode::EqTime
            | Opcode::EqDuration
            | Opcode::LtDecimal
            | Opcode::LtChar
            | Opcode::LtTime
            | Opcode::LtDuration
            | Opcode::LeDecimal
            | Opcode::LeChar
            | Opcode::LeTime
            | Opcode::LeDuration
            | Opcode::CmpFloat
            | Opcode::MakeRange
            | Opcode::RangeStart
            | Opcode::RangeEnd => {
                let r1 = a[1] as usize;
                let r2 = (fixed == 3).then(|| a[2] as usize);
                let res = {
                    let left = self.read_reg(r1);
                    let right = r2.map(|idx| self.read_reg(idx));
                    number::eval_number(self.heap, op, left, right)
                };
                match res {
                    Ok(val) => self.write_value_reg(a[0] as usize, val),
                    Err(number::NumberError::Invalid(reason)) => {
                        return Some(self.stop(reason, None, 0, None));
                    }
                    Err(number::NumberError::OutOfMemory) => return Some(self.oom()),
                }
            }
            Opcode::Move => self.move_register(base, a[0], a[1]),
            Opcode::Clear => {
                let idx = base + a[0] as usize;
                self.stack.regs[idx] = Value::Unit;
                self.stack.states[idx] = RegState::Undefined;
            }
            Opcode::Dup => {
                let val = self.read_reg(a[1] as usize).clone();
                self.write_reg(a[0] as usize, val, false);
            }
            Opcode::Drop => {
                let val = self.consume_reg(a[0] as usize);
                drop(val);
            }
            Opcode::Const => {
                let val = self.constants[a[1] as usize].clone();
                self.write_reg(a[0] as usize, val, true);
            }
            Opcode::Global => {
                let g = a[1] as usize;
                let Some(val) = self.globals.get(g).cloned() else {
                    return Some(self.stop("internal error: unset global", None, 0, None));
                };
                self.write_reg(a[0] as usize, val, true);
            }
            Opcode::SetGlobal => {
                let val = self.consume_reg(a[1] as usize);
                self.heap.make_immortal(&val);
                self.globals.set(a[0] as usize, val);
            }
            Opcode::Jump => {
                self.cur_frame_mut().pc = a[0];
                return None;
            }
            Opcode::Branch => {
                let cond = self.read_reg(a[0] as usize).as_bool();
                if let Some(trace) = self.trace
                    && let Some(coverage) = &trace.borrow().coverage
                {
                    coverage.branch(fn_idx, pc, usize::from(!cond), 2);
                }
                self.cur_frame_mut().pc = if cond { a[1] } else { a[2] };
                return None;
            }
            Opcode::Switch => {
                let tag = self.read_reg(a[0] as usize).as_tag() as usize;
                if let Some(trace) = self.trace
                    && let Some(coverage) = &trace.borrow().coverage
                {
                    coverage.branch(fn_idx, pc, tag, var_count);
                }
                self.cur_frame_mut().pc = a[1 + tag];
                return None;
            }
            Opcode::Call | Opcode::CallClosure | Opcode::TailCall | Opcode::TailCallClosure => {
                let tail = matches!(op, Opcode::TailCall | Opcode::TailCallClosure);
                let is_closure = matches!(op, Opcode::CallClosure | Opcode::TailCallClosure);
                let target_word = a[usize::from(!tail)];
                let callee_idx = if is_closure {
                    let closure_val = self.read_reg(target_word as usize);
                    let HeapObj::Closure { function, .. } = closure_val.as_heap_ref().obj() else {
                        unreachable!("CALL_CLOSURE on non-closure");
                    };
                    *function
                } else {
                    target_word
                };
                let callee = &self.file.functions[callee_idx as usize];
                let callee_regs = callee.register_types.len();
                let new_frame_bytes = frame_size_bytes(callee_regs);

                let depth = self.stack.frames.len();
                let new_depth = if tail { depth } else { depth + 1 };
                if (new_depth as u32) > self.limits.call_depth {
                    return Some(self.stop(
                        "out of stack",
                        Some("--max-depth"),
                        self.limits.call_depth as usize,
                        None,
                    ));
                }
                let base_stack = if tail {
                    *self.stack_bytes - self.cur_frame().frame_bytes
                } else {
                    *self.stack_bytes
                };
                if base_stack.saturating_add(new_frame_bytes) > self.limits.stack_size {
                    return Some(self.stop(
                        "out of stack",
                        Some("--max-stack"),
                        self.limits.stack_size,
                        None,
                    ));
                }

                let arg_regs = &a[if tail { 1 } else { 2 }..if tail { 1 } else { 2 } + var_count];
                self.stack.scratch_args.clear();
                for &reg in arg_regs {
                    let v = self.stack.regs[base + reg as usize].clone();
                    self.stack.scratch_args.push(v);
                }
                if let Some(ref mut obs) = self.observer
                    && callee_idx == obs.target
                    && obs.pending.len() < VM_OBSERVED_PENDING
                    && obs.calls.len() + obs.pending.len() < VM_OBSERVED_CALLS
                {
                    let return_depth = if tail { depth - 1 } else { depth };
                    obs.pending
                        .push((return_depth, self.stack.scratch_args.clone()));
                }
                let env_val = if is_closure {
                    Some(self.stack.regs[base + target_word as usize].clone())
                } else {
                    None
                };
                for (&reg, param) in arg_regs.iter().zip(&callee.parameters) {
                    if param.ownership == ParamOwnership::Owned {
                        let r = reg as usize;
                        if self.file.types.is_reference(fn_def.register_types[r]) {
                            let idx = base + r;
                            self.stack.states[idx] = RegState::Moved;
                            self.stack.regs[idx] = Value::Unit;
                        }
                    }
                }
                if is_closure {
                    let r = target_word as usize;
                    if self.file.types.is_reference(fn_def.register_types[r]) {
                        let idx = base + r;
                        self.stack.states[idx] = RegState::Moved;
                        self.stack.regs[idx] = Value::Unit;
                    }
                }

                if let Some(cell) = self.trace {
                    let mut tr = cell.borrow_mut();
                    if let Some(ref mut entered) = tr.entered
                        && let Some(slot) = entered.get_mut(callee_idx as usize)
                    {
                        *slot = true;
                    }
                }

                let new_base = if tail {
                    let top = self.cur_frame();
                    top.base
                } else {
                    self.stack.regs.len()
                };
                if tail {
                    for slot in &mut self.stack.regs[new_base..] {
                        *slot = Value::Unit;
                    }
                    self.stack.regs.resize(new_base + callee_regs, Value::Unit);
                    self.stack
                        .states
                        .resize(new_base + callee_regs, RegState::Undefined);
                    self.stack.states[new_base..new_base + callee_regs].fill(RegState::Undefined);
                } else {
                    self.stack.regs.resize(new_base + callee_regs, Value::Unit);
                    self.stack
                        .states
                        .resize(new_base + callee_regs, RegState::Undefined);
                }
                for (i, (param, val)) in callee
                    .parameters
                    .iter()
                    .zip(self.stack.scratch_args.drain(..))
                    .enumerate()
                {
                    self.stack.regs[new_base + i] = val;
                    self.stack.states[new_base + i] = if self.file.types.is_reference(param.ty) {
                        match param.ownership {
                            ParamOwnership::Owned => RegState::Owned,
                            ParamOwnership::Borrowed => RegState::Borrowed,
                        }
                    } else {
                        RegState::Value
                    };
                }
                if let Some(env) = env_val {
                    let env_slot = callee.parameters.len();
                    self.stack.regs[new_base + env_slot] = env;
                    self.stack.states[new_base + env_slot] = RegState::Owned;
                }

                if tail {
                    let old_bytes = {
                        let top = self.cur_frame_mut();
                        let prev = top.frame_bytes;
                        top.function = callee_idx;
                        top.pc = 0;
                        top.frame_bytes = new_frame_bytes;
                        top.reg_count = callee_regs;
                        prev
                    };
                    *self.stack_bytes = *self.stack_bytes - old_bytes + new_frame_bytes;
                } else {
                    *self.stack_bytes += new_frame_bytes;
                    self.stack.frames.push(Frame {
                        function: callee_idx,
                        pc: 0,
                        destination: a[0],
                        resume_pc: next_pc,
                        resume_ip: u32::MAX,
                        frame_bytes: new_frame_bytes,
                        base: new_base,
                        reg_count: callee_regs,
                    });
                }
                return None;
            }
            Opcode::Ret => {
                let ret_val = self.consume_reg(a[0] as usize);
                if let Some(outcome) = self.finish_return(ret_val) {
                    return Some(StepOutcome::Done(outcome));
                }
                return None;
            }
            Opcode::Stop => {
                let detail = self.read_reg(a[0] as usize).as_text().to_string();
                return Some(self.stop("stop", None, 0, Some(detail)));
            }
            Opcode::Fail => {
                let detail = self.read_reg(a[0] as usize).as_text().to_string();
                return Some(self.fail(detail));
            }
            Opcode::Construct => {
                if !self.heap.can_alloc_fields(var_count) {
                    return Some(self.oom());
                }
                let layout_idx = a[1];
                let field_regs = &a[2..2 + var_count];
                let mut fields = Vec::with_capacity(var_count);
                for &reg in field_regs {
                    fields.push(self.consume_reg(reg as usize));
                }
                match self.heap.construct(&self.file.types, layout_idx, fields) {
                    Ok(val) => self.write_reg(a[0] as usize, val, false),
                    Err(_) => return Some(self.oom()),
                }
            }
            Opcode::MakeCase => {
                let ty = a[1];
                let tag = a[2];
                if self.file.types.case_shape(ty, tag) == CaseShape::Boxed
                    && !self.heap.can_alloc_fields(var_count)
                {
                    return Some(self.oom());
                }
                let field_regs = &a[3..3 + var_count];
                let mut fields = Vec::with_capacity(var_count);
                for &reg in field_regs {
                    fields.push(self.consume_reg(reg as usize));
                }
                match self.heap.make_case(&self.file.types, ty, tag, fields) {
                    Ok(val) => self.write_reg(a[0] as usize, val, false),
                    Err(_) => return Some(self.oom()),
                }
            }
            Opcode::MakeClosure => {
                let closure_fn = a[1];
                if var_count == 0
                    && let Some(imm) = self.captureless.get(&closure_fn)
                {
                    self.write_reg(a[0] as usize, imm.clone(), false);
                } else {
                    if !self.heap.can_alloc_fields(var_count) {
                        return Some(self.oom());
                    }
                    #[expect(
                        clippy::expect_used,
                        reason = "verified bytecode guarantees closure layout exists"
                    )]
                    let layout_idx = self
                        .file
                        .types
                        .find_closure_layout(closure_fn)
                        .expect("closure layout");
                    let cap_regs = &a[2..2 + var_count];
                    let mut captures = Vec::with_capacity(var_count);
                    for &reg in cap_regs {
                        captures.push(self.consume_reg(reg as usize));
                    }
                    match self.heap.alloc_closure(layout_idx, closure_fn, captures) {
                        Ok(val) => self.write_reg(a[0] as usize, val, false),
                        Err(_) => return Some(self.oom()),
                    }
                }
            }
            Opcode::Field => {
                let obj = self.read_reg(a[1] as usize);
                let val = self.heap.extract_field(obj, a[2]);
                self.write_reg(a[0] as usize, val, false);
            }
            Opcode::MapNext
            | Opcode::MapKey
            | Opcode::MapVal
            | Opcode::SetNext
            | Opcode::SetElem => {
                let collection = self.read_reg(a[1] as usize);
                let Ok(slot) = usize::try_from(self.read_reg(a[2] as usize).as_int()) else {
                    return Some(self.stop("invalid collection cursor", None, 0, None));
                };
                let value = match op {
                    Opcode::MapNext => Some(Value::Int(
                        collection
                            .as_map()
                            .next_entry(slot)
                            .map_or(-1, |next| next as i64),
                    )),
                    Opcode::SetNext => Some(Value::Int(
                        collection
                            .as_set()
                            .next_entry(slot)
                            .map_or(-1, |next| next as i64),
                    )),
                    Opcode::MapKey | Opcode::MapVal => collection
                        .as_map()
                        .entry_at(slot)
                        .map(|(key, value)| if op == Opcode::MapKey { key } else { value }.clone()),
                    Opcode::SetElem => collection.as_set().entry_at(slot).cloned(),
                    _ => unreachable!(),
                };
                let Some(value) = value else {
                    return Some(self.stop("invalid collection cursor", None, 0, None));
                };
                self.write_reg(a[0] as usize, value, false);
            }
            Opcode::CaseField => {
                let src = a[1] as usize;
                let ty = fn_def.register_types[src];
                let obj = self.read_reg(src);
                let val = self
                    .heap
                    .extract_case_field(&self.file.types, ty, obj, a[2], a[3]);
                self.write_reg(a[0] as usize, val, false);
            }
            Opcode::SetField => {
                let needs_copy = {
                    let r = self.read_reg(a[1] as usize).as_heap_ref();
                    if r.can_mutate_in_place() {
                        None
                    } else {
                        let count = match r.obj() {
                            HeapObj::Record { fields, .. } | HeapObj::Tuple { fields, .. } => {
                                fields.len()
                            }
                            _ => unreachable!("SET_FIELD on non-Record/Tuple"),
                        };
                        Some(count)
                    }
                };
                if let Some(count) = needs_copy
                    && !self.heap.can_alloc_fields(count)
                {
                    return Some(self.oom());
                }
                let obj = self.consume_reg(a[1] as usize);
                let replacement = self.consume_reg(a[3] as usize);
                match self.heap.set_field_owned(obj, a[2], replacement) {
                    Ok(val) => self.write_reg(a[0] as usize, val, false),
                    Err(_) => return Some(self.oom()),
                }
            }
            Opcode::Equal => {
                let ty = a[1];
                let left = self.read_reg(a[2] as usize);
                let right = self.read_reg(a[3] as usize);
                let eq = value_equal(&self.file.types, self.heap.hash_key(), ty, left, right);
                self.write_value_reg(a[0] as usize, Value::Bool(eq));
            }
            Opcode::Reset => {
                let val = self.consume_reg(a[1] as usize);
                let token = self.heap.reset(val);
                let idx = base + a[0] as usize;
                self.stack.regs[idx] = Value::from_token(token);
                self.stack.states[idx] = RegState::Token;
            }
            Opcode::Reuse => {
                let tok_reg = a[1] as usize;
                let tok_idx = base + tok_reg;
                let layout_idx = a[2];
                let field_regs = &a[3..3 + var_count];
                let can_fit = match &self.stack.regs[tok_idx] {
                    Value::TokenSlot { slot, .. } => self.heap.can_reuse(Some(slot), var_count),
                    Value::TokenEmpty(_) => self.heap.can_reuse(None, var_count),
                    _ => unreachable!("expected ReuseToken"),
                };
                if !can_fit {
                    return Some(self.oom());
                }
                let mut fields = Vec::with_capacity(var_count);
                for &reg in field_regs {
                    fields.push(self.consume_reg(reg as usize));
                }
                self.stack.states[tok_idx] = RegState::Moved;
                let token = match std::mem::replace(&mut self.stack.regs[tok_idx], Value::Unit)
                    .into_token()
                {
                    Some(t) => t,
                    _ => unreachable!("expected ReuseToken"),
                };
                match self
                    .heap
                    .reuse_owned(&self.file.types, token, layout_idx, fields)
                {
                    Ok(val) => self.write_reg(a[0] as usize, val, false),
                    Err(_) => return Some(self.oom()),
                }
            }
            Opcode::FreeToken => {
                let idx = base + a[0] as usize;
                self.stack.states[idx] = RegState::Moved;
                if let Some(t) =
                    std::mem::replace(&mut self.stack.regs[idx], Value::Unit).into_token()
                {
                    self.heap.free_token(t);
                }
            }
            Opcode::Prim => {
                #[expect(
                    clippy::expect_used,
                    reason = "bytecode verifier validates every primitive id"
                )]
                let prim = PrimId::from_u32(a[1]).expect("validated prim id");
                let sig_ty = a[2];
                let modes = prim.info().params.as_bytes();
                let arg_regs = &a[3..3 + var_count];
                self.stack.scratch_args.clear();
                self.stack.scratch_args.resize(var_count, Value::Unit);
                let types = &self.file.types;
                for (i, &reg) in arg_regs.iter().enumerate() {
                    let r = reg as usize;
                    let idx = base + r;
                    if modes[i] != b'o' {
                        self.stack.scratch_args[i] = self.stack.regs[idx].clone();
                    } else {
                        let ty = fn_def.register_types[r];
                        self.stack.scratch_args[i] = if types.is_reference(ty) {
                            std::mem::replace(&mut self.stack.regs[idx], Value::Unit)
                        } else {
                            self.stack.regs[idx].clone()
                        };
                    }
                }
                let result = mo_prim::call(
                    self.heap,
                    &self.file.types,
                    prim,
                    sig_ty,
                    &mut self.stack.scratch_args,
                );
                match result {
                    Ok(val) => {
                        self.stack.scratch_args.clear();
                        for (i, &reg) in arg_regs.iter().enumerate() {
                            if modes[i] == b'o' {
                                let r = reg as usize;
                                let ty = fn_def.register_types[r];
                                if types.is_reference(ty) {
                                    self.stack.states[base + r] = RegState::Moved;
                                }
                            }
                        }
                        self.write_reg(a[0] as usize, val, false);
                    }
                    Err(err) => {
                        for (i, &reg) in arg_regs.iter().enumerate() {
                            if modes[i] == b'o' {
                                let r = reg as usize;
                                let ty = fn_def.register_types[r];
                                let idx = base + r;
                                if types.is_reference(ty)
                                    && matches!(self.stack.regs[idx], Value::Unit)
                                {
                                    self.stack.regs[idx] = std::mem::replace(
                                        &mut self.stack.scratch_args[i],
                                        Value::Unit,
                                    );
                                }
                            }
                        }
                        self.stack.scratch_args.clear();
                        match err {
                            PrimError::Overflow(kind) => {
                                let reason = match kind {
                                    "Int" => "overflow: Int",
                                    "Decimal" => "overflow: Decimal",
                                    _ => "overflow: Duration",
                                };
                                return Some(self.stop(reason, None, 0, None));
                            }
                            PrimError::DivByZero(reason)
                            | PrimError::Outside(reason)
                            | PrimError::RepeatedKey(reason) => {
                                return Some(self.stop(reason, None, 0, None));
                            }
                            PrimError::OutOfMemory(Some(reason))
                                if reason.contains("MO_LIMIT_VALUE_BYTES") =>
                            {
                                return Some(self.stop(reason, None, 0, None));
                            }
                            PrimError::OutOfMemory(_) => return Some(self.oom()),
                            PrimError::UnimplementedPrim(p) => {
                                return Some(self.stop(
                                    format!(
                                        "unimplemented primitive: {}.{}",
                                        p.info().module,
                                        p.info().name
                                    ),
                                    None,
                                    0,
                                    None,
                                ));
                            }
                        }
                    }
                }
            }
            Opcode::Host => {
                #[expect(
                    clippy::expect_used,
                    reason = "bytecode verifier validates every hostop id"
                )]
                let host_op = HostOpId::from_u32(a[1]).expect("validated hostop id");
                let modes = host_op.info().params.as_bytes();
                let arg_regs = &a[2..2 + var_count];
                let result_ty = fn_def.register_types[a[0] as usize];
                self.stack.scratch_args.clear();
                for &reg in arg_regs {
                    let v = self.stack.regs[base + reg as usize].clone();
                    self.stack.scratch_args.push(v);
                }
                let mut arg_types = Vec::with_capacity(arg_regs.len());
                for &reg in arg_regs {
                    arg_types.push(fn_def.register_types[reg as usize]);
                }
                let fake_http_wait = self.can_suspend
                    && matches!(
                        host_op,
                        HostOpId::HttpBodyReaderNext | HostOpId::HttpWsReceive
                    )
                    && !self.stack.scratch_args.is_empty()
                    && mo_host::http_server::is_fake_handle(&self.stack.scratch_args[0]);
                if scheduler::is_process_host_op(host_op) || fake_http_wait {
                    debug_assert!(modes.iter().all(|&m| m == b'b'));
                    let args = std::mem::take(&mut self.stack.scratch_args);
                    if self.can_suspend {
                        return Some(StepOutcome::ProcessOp(ProcessOpRequest {
                            op: host_op,
                            dest_reg: a[0],
                            result_ty,
                            next_pc,
                            args,
                            arg_types,
                        }));
                    }
                    return Some(self.stop(
                        "process operations require a running process scheduler",
                        None,
                        0,
                        None,
                    ));
                }
                if self.can_suspend && host_op == HostOpId::ClockSleep {
                    debug_assert!(modes.iter().all(|&m| m == b'b'));
                    let clock_val = self.stack.scratch_args[0].clone();
                    let duration_us = self.stack.scratch_args[1].as_duration();
                    self.stack.scratch_args.clear();
                    return Some(StepOutcome::ClockSleep(ClockSleepRequest {
                        clock_val,
                        duration_us,
                        dest_reg: a[0],
                        result_ty,
                        arg_types,
                        next_pc,
                    }));
                }
                if self.can_suspend && self.offload_blocking_io {
                    let cancel = Arc::new(AtomicBool::new(false));
                    let prep = mo_host::prepare_blocking_io(
                        self.host,
                        mo_host::BlockingIoRequest {
                            types: &self.file.types,
                            op: host_op,
                            result_ty,
                            args: &self.stack.scratch_args,
                            arg_types: &arg_types,
                            heap_budget: self.heap.budget().clone(),
                            cancel: Arc::clone(&cancel),
                        },
                    );
                    match prep {
                        Ok(Some(pending)) => {
                            debug_assert!(modes.iter().all(|&m| m == b'b'));
                            self.stack.scratch_args.clear();
                            return Some(StepOutcome::BlockingIo(BlockingIoSuspend {
                                pending,
                                cancel,
                                dest_reg: a[0],
                                next_pc,
                            }));
                        }
                        Ok(None) => {}
                        Err(err) => {
                            self.stack.scratch_args.clear();
                            return Some(self.host_error_step(err));
                        }
                    }
                }
                let res = self.host.call_typed(
                    self.heap,
                    &self.file.types,
                    host_op,
                    result_ty,
                    &self.stack.scratch_args,
                    &arg_types,
                );
                self.stack.scratch_args.clear();
                match res {
                    Ok(val) => {
                        for (i, &reg) in arg_regs.iter().enumerate() {
                            if modes[i] == b'o' {
                                let _ = self.consume_reg(reg as usize);
                            }
                        }
                        self.write_reg(a[0] as usize, val, false);
                    }
                    Err(err) => return Some(self.host_error_step(err)),
                }
            }
            Opcode::Sim => {
                #[expect(
                    clippy::expect_used,
                    reason = "bytecode verifier validates every simop id"
                )]
                let sim_op = SimOpId::from_u32(a[1]).expect("validated simop id");
                let descriptor = a[2];
                let tool = a[3];
                let arg_regs = &a[4..4 + var_count];
                let result_ty = fn_def.register_types[a[0] as usize];
                self.stack.scratch_args.clear();
                for &reg in arg_regs {
                    let v = self.stack.regs[base + reg as usize].clone();
                    self.stack.scratch_args.push(v);
                }
                let record_boundary = sim_op == SimOpId::Send
                    && !self
                        .stack
                        .scratch_args
                        .first()
                        .is_some_and(actor_bridge::is_in_memory_simulation);
                let player = if record_boundary {
                    self.host.trace_player()
                } else {
                    None
                };
                let res = if let Some(player) = player {
                    player.replay_actor_call(
                        self.heap,
                        &self.file.types,
                        descriptor,
                        tool,
                        result_ty,
                    )
                } else {
                    if self.can_suspend && self.offload_sim_calls {
                        match actor_bridge::prepare_async_sim_send(
                            self.file,
                            sim_op,
                            descriptor,
                            tool,
                            &self.stack.scratch_args,
                        ) {
                            Ok(Some(prepared)) => {
                                let (arg_types, recorded_args) =
                                    if record_boundary && self.host.trace_recorder().is_some() {
                                        let mut arg_types = Vec::with_capacity(arg_regs.len());
                                        for &reg in arg_regs {
                                            arg_types.push(fn_def.register_types[reg as usize]);
                                        }
                                        (arg_types, self.stack.scratch_args.clone())
                                    } else {
                                        (Vec::new(), Vec::new())
                                    };
                                self.stack.scratch_args.clear();
                                return Some(StepOutcome::SimCall(SimCallSuspend {
                                    target: prepared.target,
                                    descriptor,
                                    tool,
                                    tool_name: prepared.tool_name,
                                    encoded_args: prepared.encoded_args,
                                    dest_reg: a[0],
                                    result_ty,
                                    next_pc,
                                    record_boundary,
                                    arg_types,
                                    recorded_args,
                                }));
                            }
                            Ok(None) => {}
                            Err(report) => {
                                self.stack.scratch_args.clear();
                                return Some(self.stop(report, None, 0, None));
                            }
                        }
                    }
                    let prog = actor_core::ProgramView {
                        #[cfg(feature = "jit")]
                        native: self.native,
                        file: self.file,
                        constants: self.constants,
                        captureless: self.captureless,
                        decoded: self.decoded,
                        globals: self.globals.as_slice(),
                        trace: self.trace,
                    };
                    let res = actor_sim::exec_sim(
                        &prog,
                        self.heap,
                        sim_op,
                        descriptor,
                        tool,
                        result_ty,
                        &self.stack.scratch_args,
                    );
                    if record_boundary && let Some(recorder) = self.host.trace_recorder() {
                        let service = &self.file.services[descriptor as usize];
                        let handler = &service.tools[tool as usize];
                        let tool_name = self.file.string(handler.name).to_string();
                        let mut arg_types = Vec::with_capacity(arg_regs.len());
                        for &reg in arg_regs {
                            arg_types.push(fn_def.register_types[reg as usize]);
                        }
                        let (status, reply) = match &res {
                            Ok(v) => (0u8, Some(v)),
                            Err(_) => (1u8, None),
                        };
                        recorder.record_actor_call(
                            &self.file.types,
                            descriptor,
                            tool,
                            tool_name,
                            &arg_types,
                            &self.stack.scratch_args,
                            status,
                            result_ty,
                            reply,
                        );
                    }
                    res
                };
                self.stack.scratch_args.clear();
                match res {
                    Ok(val) => self.write_reg(a[0] as usize, val, false),
                    Err(report) => return Some(self.stop(report, None, 0, None)),
                }
            }
        }

        self.cur_frame_mut().pc = next_pc;
        None
    }
}

pub(crate) fn build_defect_from_stack(
    file: &BytecodeFile,
    stack: &VmStack,
    reason: String,
    limit_name: Option<&'static str>,
    limit: usize,
    detail: Option<String>,
) -> Defect {
    let frames: Vec<DefectFrame> = stack
        .frames
        .iter()
        .rev()
        .map(|f| DefectFrame {
            function: f.function,
            pc: f.pc,
            span: file.find_span(f.function, f.pc),
        })
        .collect();

    let mut variables = Vec::new();
    let mut variables_unavailable = false;
    if let Some(top) = stack.frames.last() {
        let fn_def = &file.functions[top.function as usize];
        let dbg = &file.debug[top.function as usize];
        if !dbg.names.is_empty() {
            match file.registers_readable(top.function, top.pc) {
                Err(_) => {
                    variables_unavailable = true;
                }
                Ok(readable) => {
                    let mut generations: Vec<(String, u32)> = Vec::new();
                    for rn in &dbg.names {
                        let reg = rn.reg as usize;
                        if rn.code_start <= top.pc
                            && top.pc < rn.code_end
                            && readable.get(reg).copied().unwrap_or(false)
                            && reg < top.reg_count
                            && matches!(
                                stack.states[top.base + reg],
                                RegState::Value | RegState::Borrowed | RegState::Owned
                            )
                        {
                            let val = &stack.regs[top.base + reg];
                            let ty = fn_def.register_types[reg];
                            let (rendered, truncated) =
                                format_defect_variable(&file.types, ty, val);
                            let name = file.string(rn.name).to_string();
                            let pos = generations.iter().position(|(n, _)| *n == name);
                            match pos {
                                Some(idx) => {
                                    if rn.code_start >= generations[idx].1 {
                                        generations[idx].1 = rn.code_start;
                                        variables[idx] = DefectVariable {
                                            name,
                                            value: rendered,
                                            truncated,
                                        };
                                    }
                                }
                                None => {
                                    generations.push((name.clone(), rn.code_start));
                                    variables.push(DefectVariable {
                                        name,
                                        value: rendered,
                                        truncated,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Defect {
        reason,
        limit_name,
        limit,
        detail,
        frames,
        variables,
        variables_unavailable,
    }
}

#[must_use]
pub fn is_actor_service(file: &BytecodeFile, svc_idx: usize) -> bool {
    file.services
        .get(svc_idx)
        .is_some_and(|svc| file.string(svc.token_env) == "_MO_DURABLE_ACTOR")
}

#[must_use]
pub fn find_actor_service_for_param(
    file: &BytecodeFile,
    main_fn: u32,
    param_idx: u32,
) -> Option<u32> {
    actor_bridge::find_actor_service_for_param(file, main_fn, param_idx)
}

#[must_use]
pub fn render_defect_raw(file: &BytecodeFile, defect: &Defect) -> String {
    let mut out = String::new();
    escape_defect_text(&mut out, &defect.reason);
    if let Some(limit_name) = defect.limit_name {
        out.push_str(&format!(" ({limit_name} = {})", defect.limit));
    }
    out.push('\n');

    if let Some(top) = defect.frames.first() {
        append_frame(&mut out, file, top);
    }
    if let Some(detail) = &defect.detail {
        out.push_str("  detail: ");
        escape_defect_text(&mut out, detail);
        out.push('\n');
    }

    let total = defect.frames.len();
    for (idx, frame) in defect.frames.iter().enumerate().skip(1) {
        if total > 8 && idx >= 4 && idx < total - 4 {
            if idx == 4 {
                out.push_str(&format!("  … {} frames …\n", total - 8));
            }
            continue;
        }
        append_frame(&mut out, file, frame);
    }

    if defect.variables_unavailable {
        out.push_str("  <variables unavailable>\n");
    } else {
        for var in &defect.variables {
            out.push_str("  ");
            escape_defect_text(&mut out, &var.name);
            out.push_str(" = ");
            out.push_str(&var.value);
            out.push('\n');
        }
    }

    out
}

#[must_use]
pub fn render_defect(file: &BytecodeFile, defect: &Defect) -> String {
    let mut out = String::from("bug: ");
    out.push_str(&render_defect_raw(file, defect));
    out
}

const DEFECT_VAR_BUDGET: usize = 4096;
const DEFECT_TRUNCATED_MARKER: &str = "… <truncated>";

fn escape_quoted_scalar(c: char, delimiter: char, starts_interpolation: bool) -> String {
    match c {
        '\n' => "\\n".to_string(),
        '\r' => "\\r".to_string(),
        '\t' => "\\t".to_string(),
        '\\' => "\\\\".to_string(),
        c if c == delimiter || starts_interpolation => format!("\\{c}"),
        c if mo_def::is_invisible_scalar(c as u32) => format!("\\u{{{:x}}}", c as u32),
        c => c.to_string(),
    }
}

fn format_defect_quoted(s: &str, delimiter: char, budget: usize) -> (String, bool) {
    let parts = || {
        s.char_indices()
            .map(|(i, c)| escape_quoted_scalar(c, delimiter, s[i..].starts_with("#{")))
    };
    let mut total = 2usize;
    let mut clipped = false;
    for part in parts() {
        if part.len() > budget.saturating_sub(total) {
            clipped = true;
            break;
        }
        total += part.len();
    }
    let reserve = 2 + if clipped {
        DEFECT_TRUNCATED_MARKER.len()
    } else {
        0
    };
    if budget < reserve {
        return ("<value unavailable>".to_string(), true);
    }
    let max_body = budget - reserve;
    let mut out = String::new();
    out.push(delimiter);
    let mut written = 0usize;
    for part in parts() {
        if written + part.len() > max_body {
            break;
        }
        out.push_str(&part);
        written += part.len();
    }
    if clipped {
        out.push_str(DEFECT_TRUNCATED_MARKER);
    }
    out.push(delimiter);
    (out, clipped)
}

fn format_defect_variable(
    types: &mo_bytecode::types::TypeTable,
    ty: u32,
    val: &Value,
) -> (String, bool) {
    match types.get(ty).kind {
        TypeKind::Text => format_defect_quoted(val.as_text(), '"', DEFECT_VAR_BUDGET),
        TypeKind::Char => {
            let mut buf = [0u8; 4];
            let s = val.as_char().encode_utf8(&mut buf);
            format_defect_quoted(s, '\'', DEFECT_VAR_BUDGET)
        }
        _ => {
            let rendered = value_print_literal(types, ty, val);
            if rendered.len() > DEFECT_VAR_BUDGET {
                ("<value unavailable>".to_string(), true)
            } else {
                (rendered, false)
            }
        }
    }
}

fn append_frame(out: &mut String, file: &BytecodeFile, frame: &DefectFrame) {
    out.push_str("  at ");
    escape_defect_text(out, file.function_name(frame.function));
    if let Some((file_idx, start, end)) = frame.span {
        out.push_str(" (");
        escape_filename(out, &file.files[file_idx as usize]);
        out.push_str(&format!(":{start}..{end})"));
    }
    out.push('\n');
}

fn escape_defect_text(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\\' => out.push_str("\\\\"),
            c if mo_def::is_invisible_scalar(c as u32) => {
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
}

fn escape_filename(out: &mut String, bytes: &[u8]) {
    let mut i = 0;
    while i < bytes.len() {
        match std::str::from_utf8(&bytes[i..]) {
            Ok(s) => {
                escape_defect_text(out, s);
                return;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    if let Ok(valid) = std::str::from_utf8(&bytes[i..i + valid_up_to]) {
                        escape_defect_text(out, valid);
                    }
                    i += valid_up_to;
                } else {
                    out.push_str(&format!("\\x{:02x}", bytes[i]));
                    i += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mo_bytecode::types::TypeTable;
    use mo_bytecode::{
        AnchorExpectation, BYTECODE_FLAGS_NONE, BYTECODE_MAGIC, BYTECODE_MAJOR, BYTECODE_MINOR,
        ConstantDef, DebugEntry, FunctionDef, Header, ModuleDef, NO_INDEX, ParameterDef, TypeDef,
    };

    #[test]
    fn defect_text_and_quoted_variables_escape_invisible_scalars() {
        let input = "é\u{80}\u{202e}\u{e0001}";
        let escaped = r"é\u{80}\u{202e}\u{e0001}";
        let mut text = String::new();
        escape_defect_text(&mut text, input);
        assert_eq!(text, escaped);
        assert_eq!(
            format_defect_quoted(input, '"', 32),
            (format!("\"{escaped}\""), false)
        );
        assert_eq!(
            format_defect_quoted(input, '"', 20),
            (format!("\"é{DEFECT_TRUNCATED_MARKER}\""), true)
        );
    }

    fn insn(op: Opcode, var_count: u32, operands: &[u32]) -> Vec<u32> {
        let mut words = Vec::with_capacity(1 + operands.len());
        words.push((var_count << mo_bytecode::OPCODE_VARIABLE_SHIFT) | u32::from(op.number()));
        words.extend_from_slice(operands);
        words
    }

    fn base_type(kind: TypeKind) -> TypeDef {
        TypeDef {
            kind,
            parameters: Vec::new(),
            result: NO_INDEX,
            function: NO_INDEX,
            capability: None,
            name_idx: None,
            name: None,
            fields: Vec::new(),
            cases: Vec::new(),
            is_reference: false,
            has_fields: false,
        }
    }

    fn synthetic_file(functions: Vec<FunctionDef>, constants: Vec<ConstantDef>) -> BytecodeFile {
        let types = TypeTable::finish(
            vec![
                base_type(TypeKind::Int),
                base_type(TypeKind::Bool),
                base_type(TypeKind::Text),
            ],
            Vec::new(),
        )
        .unwrap();
        let debug = vec![
            DebugEntry {
                spans: Vec::new(),
                names: Vec::new(),
                text: NO_INDEX,
                file: NO_INDEX,
                start: 0,
                end: 0,
                subject: NO_INDEX,
                expectation: AnchorExpectation::NotAnchor,
                lines: Vec::new(),
            };
            functions.len()
        ];
        BytecodeFile {
            header: Header {
                magic: BYTECODE_MAGIC,
                major: BYTECODE_MAJOR,
                minor: BYTECODE_MINOR,
                flags: BYTECODE_FLAGS_NONE,
                checksum: 0,
            },
            program_checksum: 0,
            strings: vec!["Main".into(), "countdown".into(), "boom".into()],
            types,
            constants,
            globals: Vec::new(),
            init: Vec::new(),
            code_offsets: vec![0; functions.len()],
            functions,
            modules: vec![ModuleDef {
                name: 0,
                types: Vec::new(),
                functions: vec![0],
                globals: Vec::new(),
                capability_mask: mo_bytecode::CAPABILITY_MASK_ALL,
            }],
            files: Vec::new(),
            debug,
            services: Vec::new(),
        }
    }

    #[test]
    fn fused_and_observed_dispatch_agree_at_every_work_cutoff() {
        let code: Vec<u32> = [
            insn(Opcode::AddInt, 0, &[2, 0, 1]),
            insn(Opcode::Const, 0, &[3, 0]),
            insn(Opcode::Move, 0, &[4, 2]),
            insn(Opcode::Move, 0, &[5, 3]),
            insn(Opcode::EqInt, 0, &[6, 4, 5]),
            insn(Opcode::Branch, 0, &[6, 21, 23]),
            insn(Opcode::Ret, 0, &[1]),
            insn(Opcode::Ret, 0, &[4]),
        ]
        .concat();
        let function = FunctionDef {
            name: 1,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![
                ParameterDef {
                    ty: 0,
                    ownership: ParamOwnership::Owned
                };
                2
            ],
            result_type: 0,
            capture_types: Vec::new(),
            register_types: vec![0, 0, 0, 0, 0, 0, 1],
            code,
        };
        let file = synthetic_file(
            vec![function],
            vec![ConstantDef {
                ty: 0,
                value: ConstantValue::Immediate64(5i64.to_le_bytes()),
            }],
        );
        let limits = Limits::default();
        let file = mo_bytecode::verify_file(&file).unwrap();
        let image = Image::init(file, limits).unwrap();
        let mut process = Process::new(&image, limits, HostContext::stdio(Vec::new(), Vec::new()));
        let summarize = |(outcome, steps)| {
            let value = match outcome {
                ControlledOutcome::Returned(value) => Ok(value.as_int()),
                ControlledOutcome::Failed(defect) | ControlledOutcome::Stopped(defect) => {
                    Err(render_defect_raw(image.file(), &defect))
                }
                ControlledOutcome::Cancelled => Err("cancelled".to_owned()),
            };
            (value, steps)
        };

        #[cfg(feature = "jit")]
        let mut jit = mo_jit::host_supports_jit().then(|| {
            let mut native =
                Process::new(&image, limits, HostContext::stdio(Vec::new(), Vec::new()));
            native.set_engine_eager(Engine::Jit).unwrap();
            assert!(image.native_for(Engine::Jit).unwrap().can_enter(0));
            native
        });

        for (lhs, expected) in [(2, Some(3)), (3, Some(6)), (i64::MAX, None)] {
            for work in 0..=8 {
                let args = vec![Value::Int(lhs), Value::Int(3)];
                let fast = summarize(process.call_controlled_inner(
                    0,
                    args.clone(),
                    None,
                    None,
                    Some(work),
                ));
                let mut observer = CallObserver::new(u32::MAX);
                let observed = summarize(process.call_controlled_inner(
                    0,
                    args.clone(),
                    None,
                    Some(&mut observer),
                    Some(work),
                ));
                assert_eq!(fast, observed, "argument {lhs}, budget {work}");
                #[cfg(feature = "jit")]
                if let Some(native) = &mut jit {
                    assert_eq!(
                        fast,
                        summarize(native.call_controlled_inner(0, args, None, None, Some(work))),
                        "native argument {lhs}, budget {work}"
                    );
                }
                if work >= 7
                    && let Some(expected) = expected
                {
                    assert_eq!(fast, (Ok(expected), 7));
                }
            }
        }
    }

    #[test]
    fn leaf_int_op_rejects_param_overwrite_and_frame_growth_clears_stale_states() {
        let sub_overwrite = FunctionDef {
            name: 1,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![ParameterDef {
                ty: 0,
                ownership: ParamOwnership::Owned,
            }],
            result_type: 0,
            capture_types: Vec::new(),
            register_types: vec![0],
            code: [
                insn(Opcode::Const, 0, &[0, 0]),
                insn(Opcode::SubInt, 0, &[0, 0, 0]),
                insn(Opcode::Ret, 0, &[0]),
            ]
            .concat(),
        };
        let mul_overwrite = FunctionDef {
            name: 1,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![ParameterDef {
                ty: 0,
                ownership: ParamOwnership::Owned,
            }],
            result_type: 0,
            capture_types: Vec::new(),
            register_types: vec![0],
            code: [
                insn(Opcode::Const, 0, &[0, 0]),
                insn(Opcode::MulInt, 0, &[0, 0, 0]),
                insn(Opcode::Ret, 0, &[0]),
            ]
            .concat(),
        };
        let small_callee = FunctionDef {
            name: 1,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: Vec::new(),
            result_type: 0,
            capture_types: Vec::new(),
            register_types: vec![0, 0, 0],
            code: [
                insn(Opcode::Const, 0, &[0, 0]),
                insn(Opcode::Const, 0, &[1, 0]),
                insn(Opcode::Const, 0, &[2, 0]),
                insn(Opcode::Ret, 0, &[2]),
            ]
            .concat(),
        };
        let bigger_callee = FunctionDef {
            name: 1,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: Vec::new(),
            result_type: 0,
            capture_types: Vec::new(),
            register_types: vec![0, 0, 0, 0, 0],
            code: [
                insn(Opcode::Const, 0, &[3, 1]),
                insn(Opcode::Const, 0, &[4, 0]),
                insn(Opcode::DivInt, 0, &[4, 4, 3]),
                insn(Opcode::Ret, 0, &[4]),
            ]
            .concat(),
        };
        let driver = FunctionDef {
            name: 1,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![ParameterDef {
                ty: 0,
                ownership: ParamOwnership::Owned,
            }],
            result_type: 0,
            capture_types: Vec::new(),
            register_types: vec![0, 0, 0, 0],
            code: [
                insn(Opcode::Call, 1, &[1, 0, 0]),
                insn(Opcode::Call, 1, &[2, 1, 0]),
                insn(Opcode::AddInt, 0, &[3, 1, 2]),
                insn(Opcode::Ret, 0, &[3]),
            ]
            .concat(),
        };
        let growth_driver = FunctionDef {
            name: 1,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: Vec::new(),
            result_type: 0,
            capture_types: Vec::new(),
            register_types: vec![0, 0],
            code: [
                insn(Opcode::Call, 0, &[0, 2]),
                insn(Opcode::Call, 0, &[1, 3]),
                insn(Opcode::Ret, 0, &[1]),
            ]
            .concat(),
        };
        let mut file = synthetic_file(
            vec![
                sub_overwrite,
                mul_overwrite,
                small_callee,
                bigger_callee,
                driver,
                growth_driver,
            ],
            vec![
                ConstantDef {
                    ty: 0,
                    value: ConstantValue::Immediate64(5i64.to_le_bytes()),
                },
                ConstantDef {
                    ty: 0,
                    value: ConstantValue::Immediate64(0i64.to_le_bytes()),
                },
            ],
        );
        let name_idx = file.strings.len() as u32;
        file.strings.push("stale_slot".to_owned());
        file.debug[3].names = vec![mo_bytecode::RegisterName {
            reg: 0,
            name: name_idx,
            code_start: 0,
            code_end: 12,
        }];
        let limits = Limits::default();
        let file = mo_bytecode::verify_file(&file).unwrap();
        let image = Image::init(file, limits).unwrap();
        let mut process = Process::new(&image, limits, HostContext::stdio(Vec::new(), Vec::new()));

        let fast = process.call_controlled_inner(4, vec![Value::Int(10)], None, None, None);
        let mut observer = CallObserver::new(u32::MAX);
        let observed =
            process.call_controlled_inner(4, vec![Value::Int(10)], None, Some(&mut observer), None);
        match (&fast.0, &observed.0) {
            (ControlledOutcome::Returned(a), ControlledOutcome::Returned(b)) => {
                assert_eq!(a.as_int(), 25);
                assert_eq!(b.as_int(), 25);
            }
            _ => unreachable!("expected both fast and observed to return 25"),
        }

        let fast_stop = process.call_controlled_inner(5, Vec::new(), None, None, None);
        let mut obs2 = CallObserver::new(u32::MAX);
        let obs_stop = process.call_controlled_inner(5, Vec::new(), None, Some(&mut obs2), None);
        match (fast_stop.0, obs_stop.0) {
            (ControlledOutcome::Stopped(df), ControlledOutcome::Stopped(do_)) => {
                assert!(
                    df.variables.is_empty(),
                    "uninitialized register must not inherit stale state: {:?}",
                    df.variables
                );
                assert_eq!(
                    render_defect_raw(image.file(), &df),
                    render_defect_raw(image.file(), &do_)
                );
            }
            _ => unreachable!("expected both fast and observed to stop identically"),
        }
    }

    #[test]
    fn tail_recursion_runs_in_constant_stack_depth() {
        let mut code = Vec::new();
        code.extend(insn(Opcode::Const, 0, &[2, 0]));
        code.extend(insn(Opcode::EqInt, 0, &[3, 0, 2]));
        code.extend(insn(Opcode::Branch, 0, &[3, 11, 13]));
        code.extend(insn(Opcode::Ret, 0, &[1]));
        code.extend(insn(Opcode::Const, 0, &[4, 1]));
        code.extend(insn(Opcode::SubInt, 0, &[5, 0, 4]));
        code.extend(insn(Opcode::AddInt, 0, &[6, 1, 4]));
        code.extend(insn(Opcode::TailCall, 2, &[0, 5, 6]));

        let func = FunctionDef {
            name: 1,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![
                ParameterDef {
                    ty: 0,
                    ownership: ParamOwnership::Owned,
                },
                ParameterDef {
                    ty: 0,
                    ownership: ParamOwnership::Owned,
                },
            ],
            result_type: 0,
            capture_types: Vec::new(),
            register_types: vec![0, 0, 0, 1, 0, 0, 0],
            code,
        };
        let constants = vec![
            ConstantDef {
                ty: 0,
                value: mo_bytecode::ConstantValue::Immediate64(0i64.to_le_bytes()),
            },
            ConstantDef {
                ty: 0,
                value: mo_bytecode::ConstantValue::Immediate64(1i64.to_le_bytes()),
            },
        ];

        let file = synthetic_file(vec![func], constants);
        let limits = Limits {
            call_depth: 4,
            ..Limits::default()
        };
        let file = mo_bytecode::verify_file(&file).unwrap();
        let image = Image::init(file, limits).unwrap();
        let mut proc = Process::new(&image, limits, HostContext::stdio(Vec::new(), Vec::new()));
        let (outcome, steps) =
            proc.call_with_budget(0, vec![Value::Int(500), Value::Int(0)], 10_000);
        match outcome {
            Outcome::Returned(v) => assert_eq!(v.as_int(), 500),
            Outcome::Failed(d) | Outcome::Stopped(d) => unreachable!("unexpected stop: {d:?}"),
        }
        #[cfg(feature = "jit")]
        if Engine::Jit.is_available() {
            assert_eq!(native_tail_with_preemption(&image, limits), (500, steps));
        }
        #[cfg(not(feature = "jit"))]
        let _ = steps;
    }

    #[cfg(feature = "jit")]
    fn native_tail_with_preemption(image: &Image, limits: Limits) -> (i64, u64) {
        image.prepare_engine_eager(Engine::Jit).unwrap();
        let jit = image.native_for(Engine::Jit).unwrap();
        let mut host = HostContext::stdio(Vec::new(), Vec::new());
        let mut stack_bytes = frame_size_bytes(image.file.functions[0].register_types.len());
        let args = vec![Value::Int(500), Value::Int(0)];
        let mut stack = VmStack::with_initial_frame(&image.file, 0, args, stack_bytes);
        let mut ctx = ExecCtx {
            native: Some(jit),
            file: &image.file,
            decoded: &image.decoded,
            constants: &image.constants,
            captureless: &image.captureless_closures,
            globals: Globals::ReadOnly(&image.globals),
            heap: &Heap::new(limits.heap_size),
            host: &mut host,
            limits,
            stack: &mut stack,
            stack_bytes: &mut stack_bytes,
            work_remaining: Some(10_000),
            reductions_left: Some(17),
            can_suspend: true,
            offload_blocking_io: false,
            offload_sim_calls: false,
            keep_running: None,
            trace: None,
            observer: None,
            pause_at_step: None,
            steps_done: 0,
            captured: None,
            inspect_target: None,
            inspected: None,
        };
        let mut yields = 0;
        loop {
            match ctx.run_step() {
                StepOutcome::Yielded => {
                    yields += 1;
                    assert_eq!(ctx.steps_done, yields * 17);
                    assert_eq!(ctx.stack.frames.len(), 1);
                    ctx.reductions_left = Some(17);
                }
                StepOutcome::Done(ControlledOutcome::Returned(value)) => {
                    assert!(yields > 1);
                    return (value.as_int(), ctx.steps_done);
                }
                _ => unreachable!("native scalar tail loop stopped"),
            }
        }
    }

    #[test]
    fn non_tail_recursion_hits_max_depth_limit() {
        let mut code = Vec::new();
        code.extend(insn(Opcode::Call, 1, &[1, 0, 0]));
        code.extend(insn(Opcode::Ret, 0, &[1]));

        let func = FunctionDef {
            name: 1,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![ParameterDef {
                ty: 0,
                ownership: ParamOwnership::Owned,
            }],
            result_type: 0,
            capture_types: Vec::new(),
            register_types: vec![0, 0],
            code,
        };
        let file = mo_bytecode::verify_file(&synthetic_file(vec![func], Vec::new())).unwrap();
        let image = Image::init(file, Limits::default()).unwrap();
        for (engine, depth) in [(Engine::Vm, 5), (Engine::Jit, 500)] {
            if !engine.is_available() {
                continue;
            }
            let limits = Limits {
                call_depth: depth,
                ..Limits::default()
            };
            let mut proc = Process::new(&image, limits, HostContext::stdio(Vec::new(), Vec::new()));
            proc.set_engine(engine).unwrap();
            let (outcome, steps) = proc.call_with_budget(0, vec![Value::Int(1)], 1_000);
            match outcome {
                Outcome::Stopped(d) => {
                    assert_eq!(d.reason, "out of stack");
                    assert_eq!(d.limit_name, Some("--max-depth"));
                    assert_eq!(d.limit, depth as usize);
                    assert_eq!(d.frames.len(), depth as usize);
                    assert_eq!(steps, u64::from(depth));
                }
                _ => unreachable!("expected --max-depth stop"),
            }
        }
    }

    #[test]
    fn vm_reset_reuse_and_set_field_unique_vs_shared() {
        use mo_bytecode::{LayoutDef, TypeField};

        let types = TypeTable::finish(
            vec![
                base_type(TypeKind::Int),
                TypeDef {
                    kind: TypeKind::Record,
                    parameters: Vec::new(),
                    result: NO_INDEX,
                    function: NO_INDEX,
                    capability: None,
                    name_idx: Some(3),
                    name: Some("Pair".into()),
                    fields: vec![
                        TypeField {
                            name_idx: Some(4),
                            name: Some("a".into()),
                            ty: 0,
                        },
                        TypeField {
                            name_idx: Some(2),
                            name: Some("b".into()),
                            ty: 0,
                        },
                    ],
                    cases: Vec::new(),
                    is_reference: true,
                    has_fields: true,
                },
            ],
            vec![LayoutDef {
                kind: LayoutKind::Record,
                ty: 1,
                case_index: NO_INDEX,
                function: NO_INDEX,
                fields: vec![0, 0],
            }],
        )
        .unwrap();

        let mut code = Vec::new();
        code.extend(insn(Opcode::Reset, 0, &[2, 0]));
        code.extend(insn(Opcode::Reuse, 2, &[3, 2, 0, 1, 1]));
        code.extend(insn(Opcode::SetField, 0, &[4, 3, 1, 1]));
        code.extend(insn(Opcode::Ret, 0, &[4]));

        let func = FunctionDef {
            name: 1,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![
                ParameterDef {
                    ty: 1,
                    ownership: ParamOwnership::Owned,
                },
                ParameterDef {
                    ty: 0,
                    ownership: ParamOwnership::Owned,
                },
            ],
            result_type: 1,
            capture_types: Vec::new(),
            register_types: vec![1, 0, 1, 1, 1],
            code,
        };
        let file = BytecodeFile {
            header: Header {
                magic: BYTECODE_MAGIC,
                major: BYTECODE_MAJOR,
                minor: BYTECODE_MINOR,
                flags: BYTECODE_FLAGS_NONE,
                checksum: 0,
            },
            program_checksum: 0,
            strings: vec![
                "Main".into(),
                "reuse_pair".into(),
                "b".into(),
                "Pair".into(),
                "a".into(),
            ],
            types,
            constants: Vec::new(),
            globals: Vec::new(),
            init: Vec::new(),
            code_offsets: vec![0],
            functions: vec![func],
            modules: vec![ModuleDef {
                name: 0,
                types: Vec::new(),
                functions: vec![0],
                globals: Vec::new(),
                capability_mask: mo_bytecode::CAPABILITY_MASK_ALL,
            }],
            files: Vec::new(),
            debug: vec![DebugEntry {
                spans: Vec::new(),
                names: Vec::new(),
                text: NO_INDEX,
                file: NO_INDEX,
                start: 0,
                end: 0,
                subject: NO_INDEX,
                expectation: AnchorExpectation::NotAnchor,
                lines: Vec::new(),
            }],
            services: Vec::new(),
        };

        let limits = Limits::default();
        let file = mo_bytecode::verify_file(&file).unwrap();
        let image = Image::init(file, limits).unwrap();
        for engine in [Engine::Vm, Engine::Jit]
            .into_iter()
            .filter(|engine| engine.is_available())
        {
            assert_reuse_and_set_field(&image, limits, engine);
        }
    }

    fn assert_reuse_and_set_field(image: &Image, limits: Limits, engine: Engine) {
        let mut proc = Process::new(image, limits, HostContext::stdio(Vec::new(), Vec::new()));

        proc.set_engine(engine).unwrap();

        let p_unique = proc
            .heap
            .construct(&image.file().types, 0, vec![Value::Int(1), Value::Int(2)])
            .unwrap();
        let addr_before = format!("{:p}", p_unique.as_heap_ref().obj());
        let peak_before = proc.heap.budget().peak();
        let out_unique = match proc.call(0, vec![p_unique, Value::Int(99)]) {
            Outcome::Returned(v) => v,
            Outcome::Failed(d) | Outcome::Stopped(d) => unreachable!("unexpected stop: {d:?}"),
        };
        assert_eq!(format!("{:p}", out_unique.as_heap_ref().obj()), addr_before);
        assert_eq!(proc.heap.budget().peak(), peak_before);
        assert_eq!(proc.heap.extract_field(&out_unique, 0).as_int(), 99);
        assert_eq!(proc.heap.extract_field(&out_unique, 1).as_int(), 99);

        let p_shared = proc
            .heap
            .construct(&image.file().types, 0, vec![Value::Int(7), Value::Int(8)])
            .unwrap();
        let keeper = p_shared.clone();
        let out_shared = match proc.call(0, vec![p_shared, Value::Int(42)]) {
            Outcome::Returned(v) => v,
            Outcome::Failed(d) | Outcome::Stopped(d) => unreachable!("unexpected stop: {d:?}"),
        };
        assert!(!keeper.as_heap_ref().ptr_eq(out_shared.as_heap_ref()));
        assert_eq!(proc.heap.extract_field(&keeper, 0).as_int(), 7);
        assert_eq!(proc.heap.extract_field(&keeper, 1).as_int(), 8);
        assert_eq!(proc.heap.extract_field(&out_shared, 0).as_int(), 42);
        assert_eq!(proc.heap.extract_field(&out_shared, 1).as_int(), 42);
    }

    #[test]
    fn defect_report_uses_registers_readable_and_omits_moved_or_dropped_regs() {
        use mo_bytecode::RegisterName;

        let mut code = Vec::new();
        code.extend(insn(Opcode::Move, 0, &[2, 0]));
        code.extend(insn(Opcode::Const, 0, &[3, 0]));
        code.extend(insn(Opcode::Move, 0, &[4, 2]));
        code.extend(insn(Opcode::Drop, 0, &[4]));
        code.extend(insn(Opcode::Stop, 0, &[3]));

        let code_end = code.len() as u32;
        let func = FunctionDef {
            name: 1,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![
                ParameterDef {
                    ty: 2,
                    ownership: ParamOwnership::Owned,
                },
                ParameterDef {
                    ty: 0,
                    ownership: ParamOwnership::Owned,
                },
            ],
            result_type: 0,
            capture_types: Vec::new(),
            register_types: vec![2, 0, 2, 2, 2],
            code,
        };
        let constants = vec![ConstantDef {
            ty: 2,
            value: ConstantValue::Text(2),
        }];
        let mut file = synthetic_file(vec![func], constants);
        file.strings.extend([
            "moved_in".into(),
            "live_int".into(),
            "dropped_tmp".into(),
            "msg".into(),
        ]);
        file.debug[0].names = vec![
            RegisterName {
                reg: 0,
                name: 3,
                code_start: 0,
                code_end,
            },
            RegisterName {
                reg: 1,
                name: 4,
                code_start: 0,
                code_end,
            },
            RegisterName {
                reg: 4,
                name: 5,
                code_start: 0,
                code_end,
            },
            RegisterName {
                reg: 3,
                name: 6,
                code_start: 0,
                code_end,
            },
        ];

        let readable = file.registers_readable(0, 11).unwrap();
        assert_eq!(readable, vec![false, true, false, true, false]);

        let limits = Limits::default();
        let file = mo_bytecode::verify_file(&file).unwrap();
        let image = Image::init(file, limits).unwrap();
        let mut proc = Process::new(&image, limits, HostContext::stdio(Vec::new(), Vec::new()));
        let text_arg = proc.heap.alloc_text("secret".into()).unwrap();
        match proc.call(0, vec![text_arg, Value::Int(123)]) {
            Outcome::Stopped(d) => {
                assert!(!d.variables_unavailable);
                assert_eq!(d.variables.len(), 2);
                assert_eq!(d.variables[0].name, "live_int");
                assert_eq!(d.variables[0].value, "123");
                assert_eq!(d.variables[1].name, "msg");
                assert_eq!(d.variables[1].value, "\"boom\"");
            }
            _ => unreachable!("expected Stop outcome"),
        }
    }
}
