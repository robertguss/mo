mod dispatch;
mod service;
mod shared;
#[cfg(test)]
mod tests;

pub(crate) use dispatch::exec_sim;
pub use shared::{ActorInspectInfo, ExportedActorState, SharedActorRuntime, inspect_actor_state};

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use mo_bytecode::{BytecodeFile, Capability, FNV_OFFSET, NO_INDEX, ServiceDef, TypeKind, fnv1a};
use mo_def::SimOpId;
use mo_def::limits::{
    MO_DEFAULT_CALL_DEPTH, MO_DEFAULT_STACK_SIZE, MO_LIMIT_SAVED_BYTES,
    MO_LIMIT_SERVICE_FAILURE_WINDOW_US, MO_LIMIT_SERVICE_FAILURES, MO_LIMIT_SERVICE_MAILBOX,
    MO_LIMIT_SERVICE_MESSAGE_MEMORY, MO_LIMIT_SERVICE_RESTART_WINDOW_US, MO_LIMIT_SERVICE_RESTARTS,
    MO_LIMIT_SERVICE_SNAPSHOT_MESSAGES, MO_LIMIT_SERVICE_WORK, MO_LIMIT_SIMULATION_TICKS,
    MO_LIMIT_STORES, MO_TIME_MAX_US, MO_TIME_MIN_US,
};
use mo_heap::print::{value_print, value_print_bounded};
use mo_heap::saved::{
    SavedError, copy_saved, decode_value, encode_value, encode_value_unshared, write_schema,
};
use mo_heap::{Heap, HeapObj, Value};
use mo_host::HostContext;

use crate::{
    ControlledOutcome, Defect, ExecCtx, Globals, Image, Limits, VmStack, frame_size_bytes,
};

thread_local! {
    static OPEN_STORES: Cell<u32> = const { Cell::new(0) };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StoreRecordKind {
    State = 1,
    Log = 2,
}

#[derive(Clone)]
struct StoreRecord {
    kind: StoreRecordKind,
    sequence: u64,
    image: u64,
    bytes: Vec<u8>,
}

struct SimStore {
    snapshot: Option<StoreRecord>,
    log: Vec<StoreRecord>,
    head: Option<u64>,
}

impl SimStore {
    fn open() -> Result<Self, ()> {
        OPEN_STORES.with(|c| {
            let cur = c.get();
            if u64::from(cur) >= MO_LIMIT_STORES {
                return Err(());
            }
            c.set(cur + 1);
            Ok(Self {
                snapshot: None,
                log: Vec::new(),
                head: None,
            })
        })
    }

    fn save_snapshot(&mut self, seq: u64, image: u64, bytes: Vec<u8>) -> bool {
        if bytes.len() as u64 > MO_LIMIT_SAVED_BYTES || seq > i64::MAX as u64 {
            return false;
        }
        self.snapshot = Some(StoreRecord {
            kind: StoreRecordKind::State,
            sequence: seq,
            image,
            bytes,
        });
        self.log.clear();
        self.head = Some(seq);
        true
    }

    fn append_log(&mut self, seq: u64, image: u64, bytes: Vec<u8>) -> bool {
        if bytes.len() as u64 > MO_LIMIT_SAVED_BYTES || seq > i64::MAX as u64 {
            return false;
        }
        let Some(cur_head) = self.head else {
            return false;
        };
        if seq != cur_head + 1 {
            return false;
        }
        self.log.push(StoreRecord {
            kind: StoreRecordKind::Log,
            sequence: seq,
            image,
            bytes,
        });
        self.head = Some(seq);
        true
    }

    fn load_records(&self) -> Vec<StoreRecord> {
        let mut out = Vec::with_capacity(usize::from(self.snapshot.is_some()) + self.log.len());
        if let Some(ref snap) = self.snapshot {
            out.push(snap.clone());
        }
        out.extend(self.log.iter().cloned());
        out
    }
}

impl Drop for SimStore {
    fn drop(&mut self) {
        OPEN_STORES.with(|c| {
            let cur = c.get();
            debug_assert!(cur > 0);
            c.set(cur.saturating_sub(1));
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceStatus {
    Ok,
    Busy,
    Down,
    Memory,
    Work,
    Defect,
    Interval,
    Store,
    SavedInvalid,
}

impl ServiceStatus {
    #[must_use]
    pub fn text(self) -> &'static str {
        match self {
            Self::Ok => "service message completed",
            Self::Busy => "service mailbox is full",
            Self::Down => "service is stopped",
            Self::Memory => "service memory limit exceeded",
            Self::Work => "service work limit exceeded",
            Self::Defect => "service handler failed",
            Self::Interval => "service timer interval must be positive",
            Self::Store => {
                "service store failed; reopen it to see whether the last change was saved"
            }
            Self::SavedInvalid => {
                "saved service data is damaged or was written by a different program; recovery refused"
            }
        }
    }
}

fn service_limits() -> Limits {
    Limits {
        stack_size: MO_DEFAULT_STACK_SIZE as usize,
        call_depth: MO_DEFAULT_CALL_DEPTH as u32,
        heap_size: (MO_LIMIT_SERVICE_MESSAGE_MEMORY - MO_DEFAULT_STACK_SIZE) as usize,
    }
}

fn image_key(file: &BytecodeFile, descriptor: u32) -> u64 {
    file.program_checksum ^ (u64::from(descriptor) << 32)
}

const LOG_RECORD_HEADER_BYTES: usize = 25;
const LOG_RECORD_LENGTH_BYTES: usize = 4;

struct LogRecordHeader {
    timer: bool,
    handler: u32,
    arrival: i64,
    count: u32,
    state_checksum: u64,
}

fn write_log_record_header(out: &mut Vec<u8>, h: &LogRecordHeader) {
    out.push(u8::from(h.timer));
    out.extend_from_slice(&h.handler.to_le_bytes());
    out.extend_from_slice(&h.arrival.to_le_bytes());
    out.extend_from_slice(&h.count.to_le_bytes());
    out.extend_from_slice(&h.state_checksum.to_le_bytes());
}

fn read_log_record_header(bytes: &[u8]) -> Option<(LogRecordHeader, usize)> {
    if bytes.len() < LOG_RECORD_HEADER_BYTES {
        return None;
    }
    let timer_b = bytes[0];
    if timer_b > 1 {
        return None;
    }
    let handler = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
    let arrival = i64::from_le_bytes([
        bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11], bytes[12],
    ]);
    let count = u32::from_le_bytes([bytes[13], bytes[14], bytes[15], bytes[16]]);
    let state_checksum = u64::from_le_bytes([
        bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23], bytes[24],
    ]);
    Some((
        LogRecordHeader {
            timer: timer_b != 0,
            handler,
            arrival,
            count,
            state_checksum,
        },
        LOG_RECORD_HEADER_BYTES,
    ))
}

pub(crate) struct ProgramView<'a> {
    #[cfg(feature = "jit")]
    pub native: Option<&'a mo_jit::CompiledJitImage>,
    pub file: &'a BytecodeFile,
    pub decoded: &'a crate::decode::DecodedCache,
    pub constants: &'a [Value],
    pub captureless: &'a HashMap<u32, Value>,
    pub globals: &'a [Option<Value>],
    pub trace: Option<&'a RefCell<crate::VmTrace>>,
}

impl<'a> ProgramView<'a> {
    pub fn from_image(image: &'a Image) -> Self {
        Self::from_image_with_engine(image, image.engine())
    }

    pub fn from_image_with_engine(image: &'a Image, engine: crate::Engine) -> Self {
        #[cfg(not(feature = "jit"))]
        let _ = engine;
        Self {
            #[cfg(feature = "jit")]
            native: image.native_for(engine),
            file: &image.file,
            decoded: &image.decoded,
            constants: &image.constants,
            captureless: &image.captureless_closures,
            globals: &image.globals,
            trace: image.trace.as_ref(),
        }
    }
}

fn invoke_service_fn(
    prog: &ProgramView<'_>,
    heap: &Heap,
    fn_idx: u32,
    args: Vec<Value>,
) -> (ServiceStatus, Option<Value>, Option<Defect>) {
    let limits = service_limits();
    let fn_def = &prog.file.functions[fn_idx as usize];
    let bytes = frame_size_bytes(fn_def.register_types.len());
    if limits.call_depth < 1 || bytes > limits.stack_size {
        return (ServiceStatus::Defect, None, None);
    }

    let mut stack = VmStack::with_initial_frame(prog.file, fn_idx, args, bytes);
    let mut stack_bytes = bytes;
    let mut dummy_host = HostContext::stdio(Vec::new(), Vec::new());

    if let Some(cell) = prog.trace {
        let mut tr = cell.borrow_mut();
        if let Some(ref mut entered) = tr.entered
            && let Some(slot) = entered.get_mut(fn_idx as usize)
        {
            *slot = true;
        }
    }

    let mut ctx = ExecCtx {
        #[cfg(feature = "jit")]
        native: prog.native,
        file: prog.file,
        decoded: prog.decoded,
        constants: prog.constants,
        captureless: prog.captureless,
        globals: Globals::ReadOnly(prog.globals),
        heap,
        host: &mut dummy_host,
        limits,
        stack: &mut stack,
        stack_bytes: &mut stack_bytes,
        work_remaining: Some(MO_LIMIT_SERVICE_WORK + 1),
        reductions_left: None,
        can_suspend: false,
        offload_blocking_io: false,
        keep_running: None,
        trace: prog.trace,
        observer: None,
        pause_at_step: None,
        steps_done: 0,
        captured: None,
        inspect_target: None,
        inspected: None,
    };

    match ctx.run_controlled() {
        ControlledOutcome::Returned(v) => (ServiceStatus::Ok, Some(v), None),
        ControlledOutcome::Cancelled => (ServiceStatus::Work, None, None),
        ControlledOutcome::Failed(d) | ControlledOutcome::Stopped(d) => {
            let is_mem =
                d.limit_name == Some("--max-heap") || d.reason.starts_with("running out of memory");
            let status = if is_mem {
                ServiceStatus::Memory
            } else {
                ServiceStatus::Defect
            };
            (status, None, Some(d))
        }
    }
}

#[derive(Clone, Copy)]
struct ServiceTime {
    now: i64,
    elapsed: u64,
}

#[derive(Clone, Copy)]
struct ServiceTimerState {
    interval: u64,
    next: u64,
    waiting: bool,
}

struct ServiceMessage {
    arrival: i64,
    handler: u32,
    timer: bool,
    arguments: Vec<Value>,
}

struct ServiceCallResult {
    function: u32,
    result_type: u32,
    status: ServiceStatus,
    returned: bool,
    updated: bool,
    value: Option<Value>,
    new_state: Option<Value>,
    defect: Option<Defect>,
}

struct FailureInfo {
    status: ServiceStatus,
    now: i64,
    function: u32,
    defect: Option<Box<Defect>>,
}

struct StepReply {
    timer: bool,
    handler: u32,
    updated: bool,
    status: ServiceStatus,
    result_type: u32,
    value: Option<Value>,
    defect: Option<Defect>,
}

struct ServiceLoop {
    descriptor: u32,
    image_key: u64,
    heap: Heap,
    state: Value,
    timers: Vec<ServiceTimerState>,
    mailbox: VecDeque<ServiceMessage>,
    running: bool,
    sequence: u64,
    snapshot_sequence: u64,
    current_encoding: Vec<u8>,
    failures: Vec<u64>,
    restarts: Vec<u64>,
    last_clock: u64,
}

struct SimulationInner {
    descriptor: u32,
    store: SimStore,
    loop_state: Option<ServiceLoop>,
    time: ServiceTime,
}

pub(crate) struct LiveActorInner {
    descriptor: u32,
    loop_state: Option<ServiceLoop>,
    base_instant: Instant,
    last_elapsed: u64,
}

enum SimHandle {
    Simulation(RefCell<SimulationInner>),
    LiveActor(RefCell<LiveActorInner>),
    SharedActor {
        descriptor: u32,
        runtime: Arc<SharedActorRuntime>,
    },
    ExternalActor {
        descriptor: u32,
        backend: Arc<dyn ActorBackend>,
    },
}
pub(crate) fn is_in_memory_simulation(value: &Value) -> bool {
    if let Value::Ref(reference) = value
        && let mo_heap::HeapObj::Capability(capability) = reference.obj()
    {
        matches!(
            capability.inner.downcast_ref::<SimHandle>(),
            Some(SimHandle::Simulation(_))
        )
    } else {
        false
    }
}

pub enum ActorCallReply {
    Ok {
        bytes: Vec<u8>,
        result_type: u32,
    },
    MutatingReply {
        is_err: bool,
        bytes: Vec<u8>,
    },
    Down,
    Failed,
    MemoryExceeded,
    CopyInFailed {
        arg_idx: usize,
        refusal: &'static str,
    },
    CopyOutFailed(&'static str),
    Other(String),
}

pub trait ActorBackend: Send + Sync + 'static {
    fn call(&self, tool: u32, tool_name: &str, encoded_args: Vec<Vec<u8>>) -> ActorCallReply;

    fn is_running(&self) -> bool {
        true
    }
}

enum RawActorReply {
    Ok { value: Value, result_type: u32 },
    Down,
    Failed,
    MemoryExceeded,
    Other(String),
}

fn execute_actor_tool(
    prog: &ProgramView<'_>,
    actor: &mut LiveActorInner,
    tool: u32,
    copied_args: &[Value],
) -> RawActorReply {
    let now = actor.clock();
    let Some(lp) = actor.loop_state.as_mut() else {
        return RawActorReply::Down;
    };
    let enq_status = lp.enqueue(prog.file, false, tool, copied_args, now);
    if enq_status == ServiceStatus::Memory {
        return RawActorReply::MemoryExceeded;
    }
    if enq_status != ServiceStatus::Ok {
        return match enq_status {
            ServiceStatus::Down => RawActorReply::Down,
            other => RawActorReply::Other(format!("Actor call: {}", other.text())),
        };
    }

    let mut reply_opt: Option<StepReply> = None;
    loop {
        let now = actor.clock();
        let Some((r, _, _)) = actor
            .loop_state
            .as_mut()
            .and_then(|lp| lp.step(prog, None, now))
        else {
            break;
        };
        if !r.timer {
            reply_opt = Some(r);
        }
    }

    let Some(reply) = reply_opt else {
        return RawActorReply::Down;
    };
    match reply.status {
        ServiceStatus::Ok => match reply.value {
            Some(raw) => RawActorReply::Ok {
                value: raw,
                result_type: reply.result_type,
            },
            None => RawActorReply::Other("Actor call: ok reply missing value".to_string()),
        },
        ServiceStatus::Down => RawActorReply::Down,
        ServiceStatus::Defect | ServiceStatus::Work | ServiceStatus::Memory => {
            RawActorReply::Failed
        }
        other => RawActorReply::Other(format!("Actor call: {}", other.text())),
    }
}

impl SimulationInner {
    fn is_running(&self) -> bool {
        self.loop_state.as_ref().is_some_and(|l| l.running)
    }

    fn format_failure(&self, file: &BytecodeFile, op: SimOpId, f: &FailureInfo) -> String {
        let service = &file.services[self.descriptor as usize];
        let tool0 = service.tools[0].function;
        let time_ty = file.functions[tool0 as usize].parameters[1].ty;
        let time_text = value_print(&file.types, time_ty, &Value::Time(f.now));
        let op_name = op.info().name;

        if f.function != NO_INDEX {
            let timer_idx = service.timers.iter().position(|t| t.interval == f.function);
            let is_start = f.function == service.start;
            let func_idx = if let Some(ti) = timer_idx {
                service.timers[ti].function
            } else {
                f.function
            };
            let fname = file.function_name(func_idx);
            let reason_str = f.defect.as_ref().map(|d| d.reason.as_str());
            let detail_str = f
                .defect
                .as_ref()
                .and_then(|d| d.detail.as_deref())
                .unwrap_or("");
            let r_sep = if reason_str.is_some() { ": " } else { "" };
            let r_txt = reason_str.unwrap_or("");
            let d_sep = if !detail_str.is_empty() { ": " } else { "" };

            if is_start {
                format!(
                    "Simulation.start at {time_text}: start value: {}{r_sep}{r_txt}{d_sep}{detail_str}",
                    f.status.text()
                )
            } else if timer_idx.is_some() {
                format!(
                    "Simulation.{op_name} at {time_text}: interval of timer {fname}: {}{r_sep}{r_txt}{d_sep}{detail_str}",
                    f.status.text()
                )
            } else {
                format!(
                    "Simulation handler {fname} at {time_text}: {}{r_sep}{r_txt}{d_sep}{detail_str}",
                    f.status.text()
                )
            }
        } else {
            format!("Simulation.{op_name} at {time_text}: {}", f.status.text())
        }
    }

    fn drain_all(
        &mut self,
        prog: &ProgramView<'_>,
        op: SimOpId,
        caller_heap: Option<&Heap>,
    ) -> Result<Option<(StepReply, Option<Value>)>, String> {
        let mut tool_reply: Option<(StepReply, Option<Value>)> = None;
        let service = &prog.file.services[self.descriptor as usize];

        loop {
            let step_res = {
                let Some(ref mut lp) = self.loop_state else {
                    break;
                };
                lp.step(prog, Some(&mut self.store), self.time)
            };
            let Some((reply, event_failure, _)) = step_res else {
                break;
            };
            if let Some(ev) = event_failure {
                return Err(self.format_failure(prog.file, op, &ev));
            }
            if reply.timer {
                if reply.status != ServiceStatus::Ok && reply.status != ServiceStatus::Store {
                    let f = FailureInfo {
                        status: reply.status,
                        now: self.time.now,
                        function: service.timers[reply.handler as usize].function,
                        defect: reply.defect.map(Box::new),
                    };
                    return Err(self.format_failure(prog.file, op, &f));
                }
            } else {
                let copied = if reply.status == ServiceStatus::Ok {
                    let (Some(to_heap), Some(raw)) = (caller_heap, reply.value.as_ref()) else {
                        return Err("Simulation reply copy-out: missing reply state".to_string());
                    };
                    match copy_saved(&prog.file.types, to_heap, reply.result_type, raw) {
                        Ok((v, _)) => Some(v),
                        Err(e) => {
                            let tool_name =
                                prog.file.string(service.tools[reply.handler as usize].name);
                            let upd = if reply.updated {
                                "; its update was committed"
                            } else {
                                ""
                            };
                            return Err(format!(
                                "Simulation reply copy-out: {}; tool {tool_name} executed{upd}; no rollback or retry",
                                e.refusal_message()
                            ));
                        }
                    }
                } else {
                    None
                };
                tool_reply = Some((reply, copied));
            }
        }
        Ok(tool_reply)
    }

    fn open_and_drain(&mut self, prog: &ProgramView<'_>, op: SimOpId) -> Result<(), String> {
        self.loop_state = None;
        match ServiceLoop::open(prog, self.descriptor, Some(&mut self.store), self.time) {
            Ok(lp) => {
                self.loop_state = Some(lp);
                self.drain_all(prog, op, None)?;
                Ok(())
            }
            Err(f) => Err(self.format_failure(prog.file, op, &f)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimulationOutcome {
    Ok,
    Running,
    Down,
    Duration,
    Ticks,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimulationSent {
    Replied,
    Rejected,
    Down,
    ToolFailed,
    Failed,
    Argument,
    TooLarge,
    Refused,
    ReplyCopy,
    Stopped,
}

#[derive(Debug, Clone)]
pub struct SimulationFailure {
    pub status: ServiceStatus,
    pub now: i64,
    pub function: u32,
    pub defect: Option<Defect>,
}

#[derive(Clone)]
pub struct SimulationReply {
    pub status: ServiceStatus,
    pub updated: bool,
    pub ty: u32,
    pub reply: Option<Value>,
    pub argument: u32,
    pub bytes: u64,
    pub refusal: Option<&'static str>,
}

impl Default for SimulationReply {
    fn default() -> Self {
        Self {
            status: ServiceStatus::Down,
            updated: false,
            ty: 0,
            reply: None,
            argument: 0,
            bytes: 0,
            refusal: None,
        }
    }
}

pub struct Simulation<'a> {
    image: &'a Image,
    descriptor: u32,
    store: SimStore,
    loop_state: Option<ServiceLoop>,
    time: ServiceTime,
    restarts: u64,
}

impl<'a> Simulation<'a> {
    #[must_use]
    pub fn new(image: &'a Image, descriptor: u32, now: i64) -> Option<Self> {
        let store = SimStore::open().ok()?;
        Some(Self {
            image,
            descriptor,
            store,
            loop_state: None,
            time: ServiceTime { now, elapsed: 0 },
            restarts: 0,
        })
    }

    #[must_use]
    pub fn running(&self) -> bool {
        self.loop_state.as_ref().is_some_and(|l| l.running)
    }

    #[must_use]
    pub fn now(&self) -> i64 {
        self.time.now
    }

    #[must_use]
    pub fn restarts(&self) -> u64 {
        self.restarts
    }

    pub fn encode(&self, out: &mut Vec<u8>) -> bool {
        let Some(ref lp) = self.loop_state else {
            return false;
        };
        let state_ty = self.image.file.services[self.descriptor as usize].state_type;
        encode_value(&self.image.file.types, state_ty, &lp.state, out).is_ok()
    }

    pub fn open(
        &mut self,
        on_failure: &mut dyn FnMut(&SimulationFailure) -> bool,
    ) -> SimulationOutcome {
        if self.running() {
            return SimulationOutcome::Running;
        }
        self.loop_state = None;
        let prog = ProgramView::from_image(self.image);
        match ServiceLoop::open(&prog, self.descriptor, Some(&mut self.store), self.time) {
            Ok(lp) => {
                self.loop_state = Some(lp);
                SimulationOutcome::Ok
            }
            Err(f) => {
                let failure = SimulationFailure {
                    status: f.status,
                    now: f.now,
                    function: f.function,
                    defect: f.defect.map(|d| *d),
                };
                let _ = on_failure(&failure);
                SimulationOutcome::Down
            }
        }
    }

    fn drain_internal(
        &mut self,
        on_failure: &mut dyn FnMut(&SimulationFailure) -> bool,
        caller_heap: Option<&Heap>,
        reply_out: Option<&mut SimulationReply>,
    ) -> (SimulationOutcome, bool, bool) {
        let prog = ProgramView::from_image(self.image);
        let service = &self.image.file.services[self.descriptor as usize];
        let mut stopped = false;
        let mut replied = false;
        let mut refused = false;
        let mut reply_slot = reply_out;

        while !stopped {
            let step_res = {
                let Some(ref mut lp) = self.loop_state else {
                    break;
                };
                lp.step(&prog, Some(&mut self.store), self.time)
            };
            let Some((step_reply, event_failure, restarted)) = step_res else {
                break;
            };
            if restarted {
                self.restarts = self.restarts.saturating_add(1);
            }
            if let Some(ev) = event_failure {
                let failure = SimulationFailure {
                    status: ev.status,
                    now: ev.now,
                    function: ev.function,
                    defect: ev.defect.map(|d| *d),
                };
                if !on_failure(&failure) {
                    stopped = true;
                }
            }
            if step_reply.timer {
                if step_reply.status != ServiceStatus::Ok
                    && step_reply.status != ServiceStatus::Store
                    && !stopped
                {
                    let failure = SimulationFailure {
                        status: step_reply.status,
                        now: self.time.now,
                        function: service.timers[step_reply.handler as usize].function,
                        defect: step_reply.defect,
                    };
                    if !on_failure(&failure) {
                        stopped = true;
                    }
                }
            } else {
                replied = true;
                if let Some(out) = reply_slot.as_deref_mut() {
                    out.status = step_reply.status;
                    out.updated = step_reply.updated;
                    out.ty = step_reply.result_type;
                    if step_reply.status == ServiceStatus::Ok {
                        if let (Some(to_heap), Some(raw)) = (caller_heap, step_reply.value.as_ref())
                        {
                            match copy_saved(
                                &self.image.file.types,
                                to_heap,
                                step_reply.result_type,
                                raw,
                            ) {
                                Ok((copied, _)) => {
                                    out.reply = Some(copied);
                                }
                                Err(err) => {
                                    out.reply = None;
                                    out.refusal = Some(err.refusal_message());
                                    refused = true;
                                    stopped = true;
                                }
                            }
                        } else {
                            out.reply = None;
                            refused = true;
                            stopped = true;
                        }
                    }
                }
            }
        }
        let outcome = if stopped {
            SimulationOutcome::Stopped
        } else {
            SimulationOutcome::Ok
        };
        (outcome, replied, refused)
    }

    pub fn drain(
        &mut self,
        on_failure: &mut dyn FnMut(&SimulationFailure) -> bool,
    ) -> SimulationOutcome {
        if self.loop_state.is_none() {
            return SimulationOutcome::Ok;
        }
        self.drain_internal(on_failure, None, None).0
    }

    pub fn send(
        &mut self,
        on_failure: &mut dyn FnMut(&SimulationFailure) -> bool,
        heap: &Heap,
        tool: u32,
        arguments: &[Value],
    ) -> (SimulationSent, SimulationReply) {
        let mut out = SimulationReply::default();
        if !self.running() {
            return (SimulationSent::Down, out);
        }
        if self.drain(on_failure) != SimulationOutcome::Ok {
            return (SimulationSent::Stopped, out);
        }
        let file = &self.image.file;
        let handler = &file.services[self.descriptor as usize].tools[tool as usize];
        let mut copied = Vec::with_capacity(handler.argument_types.len());
        let mut message_bytes: u64 = LOG_RECORD_HEADER_BYTES as u64;
        {
            let Some(ref lp) = self.loop_state else {
                return (SimulationSent::Down, out);
            };
            for (i, &arg_ty) in handler.argument_types.iter().enumerate() {
                match copy_saved(&file.types, &lp.heap, arg_ty, &arguments[i]) {
                    Ok((val, enc_len)) => {
                        copied.push(val);
                        message_bytes = message_bytes.saturating_add(4 + enc_len as u64);
                    }
                    Err(err) => {
                        out.argument = i as u32;
                        out.refusal = Some(err.refusal_message());
                        return (SimulationSent::Argument, out);
                    }
                }
            }
        }
        if !handler.read_only && message_bytes > MO_LIMIT_SAVED_BYTES {
            out.bytes = message_bytes;
            return (SimulationSent::TooLarge, out);
        }
        let enq_status = {
            let Some(ref mut lp) = self.loop_state else {
                return (SimulationSent::Down, out);
            };
            lp.enqueue(file, true, tool, &copied, self.time)
        };
        drop(copied);
        out.status = enq_status;
        if enq_status == ServiceStatus::Memory {
            return (SimulationSent::Refused, out);
        }
        if enq_status == ServiceStatus::Ok {
            let (drained, replied, refused) =
                self.drain_internal(on_failure, Some(heap), Some(&mut out));
            if refused {
                return (SimulationSent::ReplyCopy, out);
            }
            if drained != SimulationOutcome::Ok {
                out.reply = None;
                return (SimulationSent::Stopped, out);
            }
            debug_assert!(replied);
        }
        let sent = match out.status {
            ServiceStatus::Ok => {
                if out.updated || handler.read_only {
                    SimulationSent::Replied
                } else {
                    SimulationSent::Rejected
                }
            }
            ServiceStatus::Down => SimulationSent::Down,
            ServiceStatus::Defect | ServiceStatus::Work | ServiceStatus::Memory => {
                SimulationSent::ToolFailed
            }
            ServiceStatus::Busy
            | ServiceStatus::Interval
            | ServiceStatus::Store
            | ServiceStatus::SavedInvalid => SimulationSent::Failed,
        };
        (sent, out)
    }

    #[must_use]
    pub fn firings(&self, by: i64) -> Option<u64> {
        if by < 0 || i128::from(self.time.now) + i128::from(by) > i128::from(MO_TIME_MAX_US) {
            return None;
        }
        let count = if self.running() {
            self.loop_state
                .as_ref()
                .map_or(0, |lp| lp.deadlines(self.time.elapsed + by as u64).0)
        } else {
            0
        };
        Some(count)
    }

    pub fn advance(
        &mut self,
        on_failure: &mut dyn FnMut(&SimulationFailure) -> bool,
        by: i64,
    ) -> (SimulationOutcome, u64) {
        if by < 0 || i128::from(self.time.now) + i128::from(by) > i128::from(MO_TIME_MAX_US) {
            return (SimulationOutcome::Duration, 0);
        }
        let until = self.time.elapsed + by as u64;
        let target = self.time.now + by;
        let mut firings = 0u64;
        if self.running() {
            if self.drain(on_failure) != SimulationOutcome::Ok {
                return (SimulationOutcome::Stopped, 0);
            }
            firings = self.firings(by).unwrap_or(0);
            if firings > MO_LIMIT_SIMULATION_TICKS {
                return (SimulationOutcome::Ticks, firings);
            }
            loop {
                let (due, next) = match self.loop_state.as_ref() {
                    Some(lp) if lp.running => lp.deadlines(until),
                    _ => (0, 0),
                };
                if due == 0 {
                    break;
                }
                debug_assert!(next >= self.time.elapsed);
                self.time.now += (next - self.time.elapsed) as i64;
                self.time.elapsed = next;
                if self.drain(on_failure) != SimulationOutcome::Ok {
                    return (SimulationOutcome::Stopped, firings);
                }
            }
        }
        self.time = ServiceTime {
            now: target,
            elapsed: until,
        };
        (SimulationOutcome::Ok, firings)
    }

    pub fn crash(&mut self) {
        self.loop_state = None;
    }
}

pub(crate) fn find_actor_service_for_param(
    file: &BytecodeFile,
    main_fn: u32,
    param_idx: u32,
) -> Option<u32> {
    let dbg = &file.debug[main_fn as usize];
    for rn in &dbg.names {
        if rn.reg != param_idx || rn.code_start != 0 {
            continue;
        }
        let nm = file.string(rn.name);
        let mod_name = nm.strip_prefix("%actor.")?;
        for (s, svc) in file.services.iter().enumerate() {
            if !crate::is_actor_service(file, s) {
                continue;
            }
            let mname = file.string(file.modules[svc.module as usize].name);
            if mname == mod_name {
                return Some(s as u32);
            }
        }
        return None;
    }
    None
}

fn live_wall_now_us() -> i64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let us = i64::try_from(dur.as_micros()).unwrap_or(MO_TIME_MAX_US);
    us.clamp(MO_TIME_MIN_US, MO_TIME_MAX_US)
}

impl LiveActorInner {
    fn open(prog: &ProgramView<'_>, service_idx: u32) -> Result<Self, String> {
        let base_instant = Instant::now();
        let time = ServiceTime {
            now: live_wall_now_us(),
            elapsed: 0,
        };
        let lp = ServiceLoop::open(prog, service_idx, None, time)
            .map_err(|f| format!("could not start actor: {}", f.status.text()))?;
        Ok(Self {
            descriptor: service_idx,
            loop_state: Some(lp),
            base_instant,
            last_elapsed: 0,
        })
    }

    fn is_running(&self) -> bool {
        self.loop_state.as_ref().is_some_and(|l| l.running)
    }

    fn drain_pending(&mut self, prog: &ProgramView<'_>) {
        loop {
            let now = self.clock();
            let stepped = self
                .loop_state
                .as_mut()
                .and_then(|lp| lp.step(prog, None, now));
            if stepped.is_none() {
                break;
            }
        }
    }

    fn clock(&mut self) -> ServiceTime {
        let elapsed = self.base_instant.elapsed().as_micros() as u64;
        if elapsed >= self.last_elapsed {
            self.last_elapsed = elapsed;
        }
        ServiceTime {
            now: live_wall_now_us(),
            elapsed: self.last_elapsed,
        }
    }
}

pub(crate) fn make_live_actor_capability(
    image: &Image,
    engine: crate::Engine,
    heap: &Heap,
    ty: u32,
    service_idx: u32,
) -> Result<Value, String> {
    let prog = ProgramView::from_image_with_engine(image, engine);
    let inner = LiveActorInner::open(&prog, service_idx)?;
    let actor = SimHandle::LiveActor(RefCell::new(inner));
    heap.alloc_capability(Capability::Simulation, ty, Rc::new(actor))
        .map_err(|_| "running out of memory".to_string())
}

pub(crate) enum SendProcessActor {
    Shared {
        ty: u32,
        descriptor: u32,
        runtime: Arc<SharedActorRuntime>,
    },
    External {
        ty: u32,
        descriptor: u32,
        backend: Arc<dyn ActorBackend>,
    },
}

impl SendProcessActor {
    pub(crate) fn into_local(self) -> ProcessActor {
        let (ty, handle) = match self {
            Self::Shared {
                ty,
                descriptor,
                runtime,
            } => (
                ty,
                SimHandle::SharedActor {
                    descriptor,
                    runtime,
                },
            ),
            Self::External {
                ty,
                descriptor,
                backend,
            } => (
                ty,
                SimHandle::ExternalActor {
                    descriptor,
                    backend,
                },
            ),
        };
        ProcessActor {
            ty,
            inner: Rc::new(handle),
        }
    }

    pub(crate) fn restore(&self, heap: &Heap) -> Result<Value, mo_heap::HeapError> {
        let (ty, handle) = match self {
            Self::Shared {
                ty,
                descriptor,
                runtime,
            } => (
                *ty,
                SimHandle::SharedActor {
                    descriptor: *descriptor,
                    runtime: Arc::clone(runtime),
                },
            ),
            Self::External {
                ty,
                descriptor,
                backend,
            } => (
                *ty,
                SimHandle::ExternalActor {
                    descriptor: *descriptor,
                    backend: Arc::clone(backend),
                },
            ),
        };
        heap.alloc_capability(Capability::Simulation, ty, Rc::new(handle))
    }
}

pub(crate) struct ProcessActor {
    ty: u32,
    inner: Rc<dyn std::any::Any>,
}

pub(crate) fn process_actor(value: &Value) -> Option<ProcessActor> {
    let cap = value.as_capability();
    if cap.kind != Capability::Simulation || cap.inner.downcast_ref::<SimHandle>().is_none() {
        return None;
    }
    Some(ProcessActor {
        ty: cap.type_idx,
        inner: Rc::clone(&cap.inner),
    })
}

impl ProcessActor {
    pub(crate) fn try_into_send(self) -> Result<SendProcessActor, Self> {
        match self.inner.downcast_ref::<SimHandle>() {
            Some(SimHandle::SharedActor {
                descriptor,
                runtime,
            }) => Ok(SendProcessActor::Shared {
                ty: self.ty,
                descriptor: *descriptor,
                runtime: Arc::clone(runtime),
            }),
            Some(SimHandle::ExternalActor {
                descriptor,
                backend,
            }) => Ok(SendProcessActor::External {
                ty: self.ty,
                descriptor: *descriptor,
                backend: Arc::clone(backend),
            }),
            _ => Err(self),
        }
    }

    pub(crate) fn restore(&self, heap: &Heap) -> Result<Value, mo_heap::HeapError> {
        heap.alloc_capability(Capability::Simulation, self.ty, Rc::clone(&self.inner))
    }
}

pub(crate) fn make_shared_live_actor_capability(
    heap: &Heap,
    ty: u32,
    service_idx: u32,
    runtime: Arc<SharedActorRuntime>,
) -> Result<Value, String> {
    let actor = SimHandle::SharedActor {
        descriptor: service_idx,
        runtime,
    };
    heap.alloc_capability(Capability::Simulation, ty, Rc::new(actor))
        .map_err(|_| "running out of memory".to_string())
}

pub(crate) fn make_external_actor_capability(
    heap: &Heap,
    ty: u32,
    service_idx: u32,
    backend: Arc<dyn ActorBackend>,
) -> Result<Value, String> {
    let actor = SimHandle::ExternalActor {
        descriptor: service_idx,
        backend,
    };
    heap.alloc_capability(Capability::Simulation, ty, Rc::new(actor))
        .map_err(|_| "running out of memory".to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActorRebindError {
    SchemaMismatch,
    Untransferable,
    OutOfMemory,
}

#[expect(
    clippy::too_many_arguments,
    reason = "actor rebinding compares old and current bytecode descriptors, name maps, and external backends"
)]
pub(crate) fn rebind_actor_for_swap(
    old_file: &BytecodeFile,
    cur_file: &BytecodeFile,
    old_actors_by_name: &HashMap<String, u32>,
    cur_actors_by_name: &HashMap<String, u32>,
    cur_external_actors: &HashMap<u32, Arc<dyn ActorBackend>>,
    same_generation: bool,
    dst_heap: &Heap,
    dst_ty: u32,
    old_val: &Value,
) -> Result<Value, ActorRebindError> {
    let cap = old_val.as_capability();
    if cap.kind != Capability::Simulation {
        return Err(ActorRebindError::SchemaMismatch);
    }
    let Some(sim_handle) = cap.inner.downcast_ref::<SimHandle>() else {
        return Err(ActorRebindError::Untransferable);
    };
    match sim_handle {
        SimHandle::ExternalActor {
            descriptor,
            backend,
        } => {
            if same_generation {
                return dst_heap
                    .alloc_capability(
                        Capability::Simulation,
                        dst_ty,
                        Rc::new(SimHandle::ExternalActor {
                            descriptor: *descriptor,
                            backend: Arc::clone(backend),
                        }),
                    )
                    .map_err(|_| ActorRebindError::OutOfMemory);
            }
            let actor_name = old_actors_by_name
                .iter()
                .find_map(|(name, &idx)| (idx == *descriptor).then_some(name.as_str()))
                .or_else(|| {
                    old_file
                        .services
                        .get(*descriptor as usize)
                        .and_then(|s| old_file.modules.get(s.module as usize))
                        .map(|m| old_file.string(m.name))
                })
                .ok_or(ActorRebindError::SchemaMismatch)?;
            let new_idx = cur_actors_by_name
                .get(actor_name)
                .copied()
                .or_else(|| {
                    cur_file.services.iter().enumerate().find_map(|(i, s)| {
                        cur_file
                            .modules
                            .get(s.module as usize)
                            .is_some_and(|m| cur_file.string(m.name) == actor_name)
                            .then_some(i as u32)
                    })
                })
                .ok_or(ActorRebindError::SchemaMismatch)?;
            let new_backend = cur_external_actors
                .get(&new_idx)
                .map(Arc::clone)
                .unwrap_or_else(|| Arc::clone(backend));
            dst_heap
                .alloc_capability(
                    Capability::Simulation,
                    dst_ty,
                    Rc::new(SimHandle::ExternalActor {
                        descriptor: new_idx,
                        backend: new_backend,
                    }),
                )
                .map_err(|_| ActorRebindError::OutOfMemory)
        }
        SimHandle::SharedActor {
            descriptor,
            runtime,
        } => {
            if same_generation {
                dst_heap
                    .alloc_capability(
                        Capability::Simulation,
                        dst_ty,
                        Rc::new(SimHandle::SharedActor {
                            descriptor: *descriptor,
                            runtime: Arc::clone(runtime),
                        }),
                    )
                    .map_err(|_| ActorRebindError::OutOfMemory)
            } else {
                Err(ActorRebindError::SchemaMismatch)
            }
        }
        SimHandle::LiveActor(_) | SimHandle::Simulation(_) => {
            if same_generation {
                dst_heap
                    .alloc_capability(Capability::Simulation, dst_ty, Rc::clone(&cap.inner))
                    .map_err(|_| ActorRebindError::OutOfMemory)
            } else {
                Err(ActorRebindError::Untransferable)
            }
        }
    }
}
