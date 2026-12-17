use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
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
        offload_sim_calls: false,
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

fn encoded_copy(
    heap: &Heap,
    file: &BytecodeFile,
    ty: u32,
    val: &Value,
    encoded: &mut Vec<u8>,
) -> Result<Value, SavedError> {
    encoded.clear();
    let unshared = encode_value_unshared(&file.types, ty, val, encoded)?;
    if unshared {
        Ok(val.clone())
    } else {
        decode_value(heap, &file.types, ty, encoded)
    }
}

fn extract_replacement(
    heap: &Heap,
    file: &BytecodeFile,
    service: &ServiceDef,
    timer: bool,
    handler: u32,
    result_type: u32,
    value: &Value,
) -> Option<Value> {
    if !timer && service.tools[handler as usize].read_only {
        return None;
    }
    if timer {
        return Some(value.clone());
    }
    let payload = if file.types.get(result_type).kind == TypeKind::Choice {
        if value.as_tag() != 0 {
            return None;
        }
        heap.extract_case_field(&file.types, result_type, value, 0, 0)
    } else {
        value.clone()
    };
    Some(heap.extract_field(&payload, 0))
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal service handler helper forwards VM, service, and buffer state"
)]
fn call_handler(
    prog: &ProgramView<'_>,
    heap: &Heap,
    service: &ServiceDef,
    timer: bool,
    handler: u32,
    state: &Value,
    arrival: i64,
    arguments: &[Value],
    persist_buf: Option<&mut Vec<u8>>,
) -> ServiceCallResult {
    let function = if timer {
        service.timers[handler as usize].function
    } else {
        service.tools[handler as usize].function
    };
    let fn_def = &prog.file.functions[function as usize];
    let mut call_args = Vec::with_capacity(fn_def.parameters.len());
    call_args.push(state.clone());
    call_args.push(Value::Time(arrival));
    for arg in arguments {
        call_args.push(arg.clone());
    }
    let (status, value, defect) = invoke_service_fn(prog, heap, function, call_args);
    let returned = status == ServiceStatus::Ok;
    let mut result = ServiceCallResult {
        function,
        result_type: fn_def.result_type,
        status,
        returned,
        updated: false,
        value,
        new_state: None,
        defect,
    };
    if !returned {
        return result;
    }
    let Some(val_ref) = result.value.as_ref() else {
        return result;
    };
    let Some(next) = extract_replacement(
        heap,
        prog.file,
        service,
        timer,
        handler,
        fn_def.result_type,
        val_ref,
    ) else {
        return result;
    };
    if let Some(encoded) = persist_buf {
        match encoded_copy(heap, prog.file, service.state_type, &next, encoded) {
            Ok(copied) => {
                result.new_state = Some(copied);
                result.updated = true;
            }
            Err(_) => {
                result.status = ServiceStatus::Memory;
            }
        }
    } else {
        result.new_state = Some(next);
        result.updated = true;
    }
    result
}

fn record_window(times: &mut Vec<u64>, now: u64, window: u64) -> usize {
    times.retain(|&t| now.saturating_sub(t) < window);
    times.push(now);
    times.len()
}

fn advance_timer_state(timer: &mut ServiceTimerState, elapsed: u64) {
    let diff = u128::from(elapsed) - u128::from(timer.next);
    let interval = u128::from(timer.interval);
    let steps = diff / interval + 1;
    let next = u128::from(timer.next) + steps * interval;
    timer.next = u64::try_from(next).unwrap_or(u64::MAX);
}

impl ServiceLoop {
    fn open(
        prog: &ProgramView<'_>,
        descriptor: u32,
        store: Option<&mut SimStore>,
        time: ServiceTime,
    ) -> Result<Self, FailureInfo> {
        let service = &prog.file.services[descriptor as usize];
        let limits = service_limits();
        let heap = Heap::new(limits.heap_size);
        let ikey = image_key(prog.file, descriptor);

        let mut timers = Vec::with_capacity(service.timers.len());
        for t in &service.timers {
            let (status, val, defect) = invoke_service_fn(prog, &heap, t.interval, Vec::new());
            if status != ServiceStatus::Ok {
                return Err(FailureInfo {
                    status,
                    now: time.now,
                    function: t.interval,
                    defect: defect.map(Box::new),
                });
            }
            let Some(val) = val else {
                return Err(FailureInfo {
                    status: ServiceStatus::Defect,
                    now: time.now,
                    function: t.interval,
                    defect: None,
                });
            };
            let interval = val.as_duration();
            if interval <= 0 {
                return Err(FailureInfo {
                    status: ServiceStatus::Interval,
                    now: time.now,
                    function: t.interval,
                    defect: None,
                });
            }
            timers.push(ServiceTimerState {
                interval: interval as u64,
                next: time.elapsed,
                waiting: false,
            });
        }

        let mut sequence = 0u64;
        let mut snapshot_sequence = 0u64;
        let mut current_encoding = Vec::new();
        let mut found = false;
        let mut snapshot_due = false;
        let mut state_opt: Option<Value> = None;

        if let Some(ref st) = store {
            let records = st.load_records();
            for rec in records {
                if rec.image != ikey {
                    return Err(FailureInfo {
                        status: ServiceStatus::SavedInvalid,
                        now: time.now,
                        function: NO_INDEX,
                        defect: None,
                    });
                }
                if rec.kind == StoreRecordKind::State {
                    if found {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    }
                    let Ok(decoded) =
                        decode_value(&heap, &prog.file.types, service.state_type, &rec.bytes)
                    else {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    };
                    current_encoding = rec.bytes;
                    state_opt = Some(decoded);
                    found = true;
                    sequence = rec.sequence;
                    snapshot_sequence = rec.sequence;
                } else {
                    if !found || rec.sequence != sequence + 1 {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    }
                    let Some((hdr, mut pos)) = read_log_record_header(&rec.bytes) else {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    };
                    if !(MO_TIME_MIN_US..=MO_TIME_MAX_US).contains(&hdr.arrival)
                        || (hdr.handler as usize)
                            >= if hdr.timer {
                                service.timers.len()
                            } else {
                                service.tools.len()
                            }
                    {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    }
                    let expected_arg_types = if hdr.timer {
                        &[][..]
                    } else {
                        let tool = &service.tools[hdr.handler as usize];
                        if tool.read_only {
                            return Err(FailureInfo {
                                status: ServiceStatus::SavedInvalid,
                                now: time.now,
                                function: NO_INDEX,
                                defect: None,
                            });
                        }
                        &tool.argument_types[..]
                    };
                    if hdr.count as usize != expected_arg_types.len() {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    }
                    let mut decoded_args = Vec::with_capacity(expected_arg_types.len());
                    for &arg_ty in expected_arg_types {
                        if pos + LOG_RECORD_LENGTH_BYTES > rec.bytes.len() {
                            return Err(FailureInfo {
                                status: ServiceStatus::SavedInvalid,
                                now: time.now,
                                function: NO_INDEX,
                                defect: None,
                            });
                        }
                        let alen = u32::from_le_bytes([
                            rec.bytes[pos],
                            rec.bytes[pos + 1],
                            rec.bytes[pos + 2],
                            rec.bytes[pos + 3],
                        ]) as usize;
                        pos += LOG_RECORD_LENGTH_BYTES;
                        if pos + alen > rec.bytes.len() {
                            return Err(FailureInfo {
                                status: ServiceStatus::SavedInvalid,
                                now: time.now,
                                function: NO_INDEX,
                                defect: None,
                            });
                        }
                        let Ok(v) = decode_value(
                            &heap,
                            &prog.file.types,
                            arg_ty,
                            &rec.bytes[pos..pos + alen],
                        ) else {
                            return Err(FailureInfo {
                                status: ServiceStatus::SavedInvalid,
                                now: time.now,
                                function: NO_INDEX,
                                defect: None,
                            });
                        };
                        decoded_args.push(v);
                        pos += alen;
                    }
                    if pos != rec.bytes.len() {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    }
                    let mut encoded = Vec::new();
                    let Some(cur_state) = state_opt.as_ref() else {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    };
                    let call = call_handler(
                        prog,
                        &heap,
                        service,
                        hdr.timer,
                        hdr.handler,
                        cur_state,
                        hdr.arrival,
                        &decoded_args,
                        Some(&mut encoded),
                    );
                    if !call.updated {
                        let status = if !call.returned
                            && matches!(call.status, ServiceStatus::Memory | ServiceStatus::Work)
                        {
                            call.status
                        } else {
                            ServiceStatus::SavedInvalid
                        };
                        return Err(FailureInfo {
                            status,
                            now: time.now,
                            function: call.function,
                            defect: call.defect.map(Box::new),
                        });
                    }
                    if fnv1a(FNV_OFFSET, &encoded) != hdr.state_checksum {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: call.function,
                            defect: None,
                        });
                    }
                    current_encoding = encoded;
                    state_opt = call.new_state;
                    sequence = rec.sequence;
                }
            }
            if found
                && sequence != snapshot_sequence
                && sequence.is_multiple_of(MO_LIMIT_SERVICE_SNAPSHOT_MESSAGES)
            {
                snapshot_due = true;
            }
        }

        let mut initial_encoded = Vec::new();
        let state = if let Some(s) = state_opt {
            s
        } else {
            let (status, val, defect) = invoke_service_fn(prog, &heap, service.start, Vec::new());
            if status != ServiceStatus::Ok {
                return Err(FailureInfo {
                    status,
                    now: time.now,
                    function: service.start,
                    defect: defect.map(Box::new),
                });
            }
            let Some(raw_state) = val else {
                return Err(FailureInfo {
                    status: ServiceStatus::Defect,
                    now: time.now,
                    function: service.start,
                    defect: None,
                });
            };
            if store.is_some() {
                match encoded_copy(
                    &heap,
                    prog.file,
                    service.state_type,
                    &raw_state,
                    &mut initial_encoded,
                ) {
                    Ok(copied) => {
                        snapshot_due = true;
                        copied
                    }
                    Err(_) => {
                        return Err(FailureInfo {
                            status: ServiceStatus::Memory,
                            now: time.now,
                            function: service.start,
                            defect: None,
                        });
                    }
                }
            } else {
                raw_state
            }
        };

        if let Some(st) = store
            && snapshot_due
        {
            let bytes = if !initial_encoded.is_empty() {
                initial_encoded.clone()
            } else {
                current_encoding.clone()
            };
            if !st.save_snapshot(sequence, ikey, bytes) {
                return Err(FailureInfo {
                    status: ServiceStatus::Store,
                    now: time.now,
                    function: NO_INDEX,
                    defect: None,
                });
            }
            snapshot_sequence = sequence;
        }
        if !initial_encoded.is_empty() {
            current_encoding = initial_encoded;
        }

        let mut svc = Self {
            descriptor,
            image_key: ikey,
            heap,
            state,
            timers,
            mailbox: VecDeque::new(),
            running: true,
            sequence,
            snapshot_sequence,
            current_encoding,
            failures: Vec::new(),
            restarts: Vec::new(),
            last_clock: time.elapsed,
        };
        svc.start_timers(time);
        Ok(svc)
    }

    fn poll_timers(&mut self, time: ServiceTime) {
        self.last_clock = time.elapsed;
        for t in &mut self.timers {
            if t.waiting && t.next <= time.elapsed {
                advance_timer_state(t, time.elapsed);
            }
        }
        while (self.mailbox.len() as u64) < MO_LIMIT_SERVICE_MAILBOX {
            let mut first: Option<usize> = None;
            for (i, t) in self.timers.iter().enumerate() {
                if !t.waiting
                    && t.next <= time.elapsed
                    && first.is_none_or(|f| t.next < self.timers[f].next)
                {
                    first = Some(i);
                }
            }
            let Some(idx) = first else { break };
            self.mailbox.push_back(ServiceMessage {
                arrival: time.now,
                handler: idx as u32,
                timer: true,
                arguments: Vec::new(),
            });
            self.timers[idx].waiting = true;
            advance_timer_state(&mut self.timers[idx], time.elapsed);
        }
    }

    fn start_timers(&mut self, time: ServiceTime) {
        for t in &mut self.timers {
            t.waiting = false;
            t.next = time.elapsed;
        }
        self.poll_timers(time);
    }

    fn deadlines(&self, until: u64) -> (u64, u64) {
        debug_assert!(self.mailbox.is_empty());
        if !self.running {
            return (0, 0);
        }
        let mut count: u128 = 0;
        let mut first: u128 = u128::from(u64::MAX) + 1;
        for t in &self.timers {
            if t.next > until {
                continue;
            }
            count += (u128::from(until) - u128::from(t.next)) / u128::from(t.interval) + 1;
            if u128::from(t.next) < first {
                first = u128::from(t.next);
            }
        }
        let next = if count != 0 { first as u64 } else { 0 };
        let clamped = u64::try_from(count).unwrap_or(u64::MAX);
        (clamped, next)
    }

    fn enqueue(
        &mut self,
        file: &BytecodeFile,
        has_store: bool,
        tool: u32,
        arguments: &[Value],
        time: ServiceTime,
    ) -> ServiceStatus {
        if !self.running {
            return ServiceStatus::Down;
        }
        if (self.mailbox.len() as u64) >= MO_LIMIT_SERVICE_MAILBOX {
            return ServiceStatus::Busy;
        }
        let handler = &file.services[self.descriptor as usize].tools[tool as usize];
        let mut stored_args = Vec::with_capacity(arguments.len());
        let mut payload = LOG_RECORD_HEADER_BYTES;
        let mut encoded = Vec::new();
        for (i, arg) in arguments.iter().enumerate() {
            let arg_ty = handler.argument_types[i];
            if handler.read_only || !has_store {
                stored_args.push(arg.clone());
            } else {
                match encoded_copy(&self.heap, file, arg_ty, arg, &mut encoded) {
                    Ok(v) => {
                        payload = payload.saturating_add(LOG_RECORD_LENGTH_BYTES + encoded.len());
                        if (payload as u64) > MO_LIMIT_SAVED_BYTES {
                            return ServiceStatus::Memory;
                        }
                        stored_args.push(v);
                    }
                    Err(_) => return ServiceStatus::Memory,
                }
            }
        }
        self.mailbox.push_back(ServiceMessage {
            arrival: time.now,
            handler: tool,
            timer: false,
            arguments: stored_args,
        });
        ServiceStatus::Ok
    }

    fn persist(
        &mut self,
        file: &BytecodeFile,
        store: &mut SimStore,
        msg: &ServiceMessage,
        encoded_state: &[u8],
    ) -> bool {
        let mut bytes = Vec::new();
        let count = if msg.timer {
            0
        } else {
            file.services[self.descriptor as usize].tools[msg.handler as usize]
                .argument_types
                .len() as u32
        };
        let header = LogRecordHeader {
            timer: msg.timer,
            handler: msg.handler,
            arrival: msg.arrival,
            count,
            state_checksum: fnv1a(FNV_OFFSET, encoded_state),
        };
        write_log_record_header(&mut bytes, &header);
        let mut arg_buf = Vec::new();
        for i in 0..count as usize {
            arg_buf.clear();
            let arg_ty = file.services[self.descriptor as usize].tools[msg.handler as usize]
                .argument_types[i];
            if encode_value(&file.types, arg_ty, &msg.arguments[i], &mut arg_buf).is_err() {
                return false;
            }
            bytes.extend_from_slice(&(arg_buf.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&arg_buf);
        }
        if !store.append_log(self.sequence + 1, self.image_key, bytes) {
            return false;
        }
        self.sequence += 1;
        if self
            .sequence
            .is_multiple_of(MO_LIMIT_SERVICE_SNAPSHOT_MESSAGES)
        {
            if !store.save_snapshot(self.sequence, self.image_key, encoded_state.to_vec()) {
                return false;
            }
            self.snapshot_sequence = self.sequence;
        }
        true
    }

    fn drain_mailbox(&mut self, keep_tools: bool) {
        let old = std::mem::take(&mut self.mailbox);
        for msg in old {
            if keep_tools && !msg.timer {
                self.mailbox.push_back(msg);
            }
        }
    }

    fn supervise(&mut self, time: ServiceTime) -> bool {
        let fail_count = record_window(
            &mut self.failures,
            time.elapsed,
            MO_LIMIT_SERVICE_FAILURE_WINDOW_US,
        );
        if (fail_count as u64) != MO_LIMIT_SERVICE_FAILURES {
            return false;
        }
        self.failures.clear();
        let restart_count = record_window(
            &mut self.restarts,
            time.elapsed,
            MO_LIMIT_SERVICE_RESTART_WINDOW_US,
        );
        self.running = (restart_count as u64) != MO_LIMIT_SERVICE_RESTARTS;
        self.drain_mailbox(self.running);
        if self.running {
            self.start_timers(time);
        }
        true
    }

    fn step(
        &mut self,
        prog: &ProgramView<'_>,
        store: Option<&mut SimStore>,
        time: ServiceTime,
    ) -> Option<(StepReply, Option<FailureInfo>, bool)> {
        if !self.running {
            return None;
        }
        self.poll_timers(time);
        let msg = self.mailbox.pop_front()?;
        if msg.timer {
            self.timers[msg.handler as usize].waiting = false;
        }
        let service = &prog.file.services[self.descriptor as usize];
        let mut encoded = Vec::new();
        let call = call_handler(
            prog,
            &self.heap,
            service,
            msg.timer,
            msg.handler,
            &self.state,
            msg.arrival,
            &msg.arguments,
            if store.is_some() {
                Some(&mut encoded)
            } else {
                None
            },
        );

        let mut status = call.status;
        let mut updated = call.updated;
        let mut event_failure: Option<FailureInfo> = None;

        if call.returned {
            if status != ServiceStatus::Ok {
            } else if updated {
                if let Some(st) = store {
                    if !self.persist(prog.file, st, &msg, &encoded) {
                        status = ServiceStatus::Store;
                        updated = false;
                        self.running = false;
                        event_failure = Some(FailureInfo {
                            status: ServiceStatus::Store,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    } else {
                        self.current_encoding = encoded;
                    }
                }
                if updated && let Some(next_state) = call.new_state {
                    self.state = next_state;
                }
            }
        }

        let reply_value = if call.returned && status == ServiceStatus::Ok {
            call.value
        } else {
            None
        };
        let reply = StepReply {
            timer: msg.timer,
            handler: msg.handler,
            updated,
            status,
            result_type: call.result_type,
            value: reply_value,
            defect: call.defect,
        };

        let mut restarted = false;
        if !call.returned || status == ServiceStatus::Memory {
            restarted = self.supervise(time);
        }
        if !self.running {
            self.drain_mailbox(false);
        } else {
            self.poll_timers(time);
        }
        Some((reply, event_failure, restarted))
    }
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

pub enum ActorReplySink {
    Channel(SyncSender<ActorCallReply>),
    Callback(Box<dyn FnOnce(ActorCallReply) + Send + 'static>),
}

impl ActorReplySink {
    pub fn send(self, reply: ActorCallReply) {
        match self {
            Self::Channel(tx) => {
                let _ = tx.send(reply);
            }
            Self::Callback(cb) => cb(reply),
        }
    }
}

pub trait ActorBackend: Send + Sync + 'static {
    fn call(&self, tool: u32, tool_name: &str, encoded_args: Vec<Vec<u8>>) -> ActorCallReply;

    fn call_async(
        &self,
        tool: u32,
        tool_name: &str,
        encoded_args: Vec<Vec<u8>>,
        cancel: Arc<AtomicBool>,
        on_reply: Box<dyn FnOnce(ActorCallReply) + Send + 'static>,
    ) {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        on_reply(self.call(tool, tool_name, encoded_args));
    }

    fn is_running(&self) -> bool {
        true
    }
}

pub(crate) enum AsyncSimTarget {
    Shared {
        descriptor: u32,
        runtime: Arc<SharedActorRuntime>,
    },
    External {
        backend: Arc<dyn ActorBackend>,
    },
}

impl AsyncSimTarget {
    pub(crate) fn call_async(
        self,
        tool: u32,
        tool_name: &str,
        encoded_args: Vec<Vec<u8>>,
        cancel: Arc<AtomicBool>,
        on_reply: Box<dyn FnOnce(ActorCallReply) + Send + 'static>,
    ) {
        match self {
            Self::Shared {
                descriptor,
                runtime,
            } => runtime.call_async(descriptor, tool, encoded_args, cancel, on_reply),
            Self::External { backend } => {
                backend.call_async(tool, tool_name, encoded_args, cancel, on_reply);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActorInspectInfo {
    pub name: String,
    pub descriptor: u32,
    pub durable: bool,
    pub running: bool,
    pub call_count: u64,
    pub state_summary: String,
    pub moldable_json: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedActorState {
    pub name: String,
    pub schema_bytes: Vec<u8>,
    pub state_bytes: Vec<u8>,
}

enum ActorRuntimeMsg {
    Call {
        descriptor: u32,
        tool: u32,
        encoded_args: Vec<Vec<u8>>,
        cancel: Arc<AtomicBool>,
        reply: ActorReplySink,
    },
    Inspect {
        reply: SyncSender<Vec<ActorInspectInfo>>,
    },
    ExportStates {
        reply: SyncSender<Vec<ExportedActorState>>,
    },
}

pub struct SharedActorRuntime {
    tx: Mutex<Option<Sender<ActorRuntimeMsg>>>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl SharedActorRuntime {
    pub fn start(
        wire: Arc<Vec<u8>>,
        limits: Limits,
        actor_services: Vec<u32>,
    ) -> Result<Arc<Self>, String> {
        Self::start_with_states(wire, limits, actor_services, Vec::new())
    }

    pub fn start_with_states(
        wire: Arc<Vec<u8>>,
        limits: Limits,
        actor_services: Vec<u32>,
        initial_states: Vec<ExportedActorState>,
    ) -> Result<Arc<Self>, String> {
        let (tx, rx) = mpsc::channel::<ActorRuntimeMsg>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        let handle = thread::Builder::new()
            .name("mo-api-actors".to_string())
            .stack_size(2 << 20)
            .spawn(move || {
                shared_actor_thread_main(
                    &wire,
                    limits,
                    &actor_services,
                    initial_states,
                    rx,
                    ready_tx,
                )
            })
            .map_err(|e| format!("could not start shared actor thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Arc::new(Self {
                tx: Mutex::new(Some(tx)),
                handle: Mutex::new(Some(handle)),
            })),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err("shared actor runtime exited before reporting readiness".to_string())
            }
        }
    }

    fn call(&self, descriptor: u32, tool: u32, encoded_args: Vec<Vec<u8>>) -> ActorCallReply {
        let sender = {
            let guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        };
        let Some(tx) = sender else {
            return ActorCallReply::Down;
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if tx
            .send(ActorRuntimeMsg::Call {
                descriptor,
                tool,
                encoded_args,
                cancel: Arc::new(AtomicBool::new(false)),
                reply: ActorReplySink::Channel(reply_tx),
            })
            .is_err()
        {
            return ActorCallReply::Down;
        }
        reply_rx.recv().unwrap_or(ActorCallReply::Down)
    }

    pub(crate) fn call_async(
        &self,
        descriptor: u32,
        tool: u32,
        encoded_args: Vec<Vec<u8>>,
        cancel: Arc<AtomicBool>,
        on_reply: Box<dyn FnOnce(ActorCallReply) + Send + 'static>,
    ) {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let sender = {
            let guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        };
        let Some(tx) = sender else {
            on_reply(ActorCallReply::Down);
            return;
        };
        if let Err(mpsc::SendError(ActorRuntimeMsg::Call { reply, .. })) =
            tx.send(ActorRuntimeMsg::Call {
                descriptor,
                tool,
                encoded_args,
                cancel,
                reply: ActorReplySink::Callback(on_reply),
            })
        {
            reply.send(ActorCallReply::Down);
        }
    }

    #[must_use]
    pub fn inspect_actors(&self) -> Vec<ActorInspectInfo> {
        let sender = {
            let guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        };
        let Some(tx) = sender else {
            return Vec::new();
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if tx
            .send(ActorRuntimeMsg::Inspect { reply: reply_tx })
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.recv().unwrap_or_default()
    }

    #[must_use]
    pub fn export_states(&self) -> Vec<ExportedActorState> {
        let sender = {
            let guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        };
        let Some(tx) = sender else {
            return Vec::new();
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if tx
            .send(ActorRuntimeMsg::ExportStates { reply: reply_tx })
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.recv().unwrap_or_default()
    }
}

impl Drop for SharedActorRuntime {
    fn drop(&mut self) {
        {
            let mut guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = guard.take();
        }
        let handle = self
            .handle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(h) = handle
            && h.thread().id() != thread::current().id()
        {
            let _ = h.join();
        }
    }
}

struct SharedActorSlot {
    actor: LiveActorInner,
    name: String,
    durable: bool,
    schema_bytes: Vec<u8>,
    call_count: u64,
}

fn push_json_escaped(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn encode_inspect_view_value(
    types: &mo_bytecode::types::TypeTable,
    ty: u32,
    val: &Value,
    out: &mut String,
) -> bool {
    let t = types.get(ty);
    if t.kind != TypeKind::Choice {
        return false;
    }
    let tag = val.as_tag() as usize;
    let Some(case_def) = t.cases.get(tag) else {
        return false;
    };
    let case_name = case_def.name.as_str();
    let fields: Vec<Value> = match val {
        Value::ChoiceRef { payload, .. } => match payload.obj() {
            HeapObj::CaseBlock { fields, .. } => fields.clone(),
            _ => vec![Value::Ref(payload.clone())],
        },
        _ => Vec::new(),
    };
    match case_name {
        "Summary" if !fields.is_empty() => {
            out.push_str("{\"kind\":\"summary\",\"text\":");
            push_json_escaped(out, fields[0].as_text());
            out.push('}');
            true
        }
        "Table" if fields.len() >= 3 => {
            out.push_str("{\"kind\":\"table\",\"title\":");
            push_json_escaped(out, fields[0].as_text());
            out.push_str(",\"columns\":[");
            for (i, c) in fields[1].as_list().iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                push_json_escaped(out, c.as_text());
            }
            out.push_str("],\"rows\":[");
            for (i, r) in fields[2].as_list().iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('[');
                for (j, cell) in r.as_list().iter().enumerate() {
                    if j > 0 {
                        out.push(',');
                    }
                    push_json_escaped(out, cell.as_text());
                }
                out.push(']');
            }
            out.push_str("]}");
            true
        }
        "Tree" if fields.len() >= 2 => {
            let child_list_ty = case_def.fields.get(1).map_or(ty, |f| f.ty);
            let child_ty = types
                .get(child_list_ty)
                .parameters
                .first()
                .copied()
                .unwrap_or(ty);
            out.push_str("{\"kind\":\"tree\",\"label\":");
            push_json_escaped(out, fields[0].as_text());
            out.push_str(",\"children\":[");
            for (i, ch) in fields[1].as_list().iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if !encode_inspect_view_value(types, child_ty, ch, out) {
                    return false;
                }
            }
            out.push_str("]}");
            true
        }
        "KeyValues" if fields.len() >= 2 => {
            out.push_str("{\"kind\":\"key_values\",\"title\":");
            push_json_escaped(out, fields[0].as_text());
            out.push_str(",\"entries\":[");
            for (i, entry) in fields[1].as_list().iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let pair_fields = match entry {
                    Value::Ref(h) => match h.obj() {
                        HeapObj::Tuple { fields, .. } => fields.as_slice(),
                        _ => &[],
                    },
                    _ => &[],
                };
                if pair_fields.len() < 2 {
                    return false;
                }
                out.push('[');
                push_json_escaped(out, pair_fields[0].as_text());
                out.push(',');
                push_json_escaped(out, pair_fields[1].as_text());
                out.push(']');
            }
            out.push_str("]}");
            true
        }
        "Diff" if fields.len() >= 2 => {
            out.push_str("{\"kind\":\"diff\",\"before\":");
            push_json_escaped(out, fields[0].as_text());
            out.push_str(",\"after\":");
            push_json_escaped(out, fields[1].as_text());
            out.push('}');
            true
        }
        _ => false,
    }
}

fn eval_actor_moldable_state(
    prog: &ProgramView<'_>,
    descriptor: u32,
    heap: &Heap,
    state: &Value,
) -> Option<String> {
    let file = prog.file;
    let svc = &file.services[descriptor as usize];
    let mod_name = file.string(file.modules[svc.module as usize].name);
    let view_name = format!("{mod_name}.inspect_view");
    let text_name = format!("{mod_name}.inspect");
    let fn_idx = file.functions.iter().enumerate().find_map(|(idx, f)| {
        let nm = file.string(f.name);
        if (nm == view_name || nm == text_name)
            && f.parameters.len() == 1
            && f.parameters[0].ty == svc.state_type
        {
            Some(idx as u32)
        } else {
            None
        }
    })?;
    let fn_def = &file.functions[fn_idx as usize];
    let limits = service_limits();
    let frame_bytes = frame_size_bytes(fn_def.register_types.len());
    if frame_bytes > limits.stack_size {
        return None;
    }
    let mut host = HostContext::stdio(Vec::new(), Vec::new());
    let mut stack = VmStack::with_initial_frame(file, fn_idx, vec![state.clone()], frame_bytes);
    let mut stack_bytes = frame_bytes;
    let mut ctx = ExecCtx {
        #[cfg(feature = "jit")]
        native: None,
        file,
        decoded: prog.decoded,
        heap,
        constants: prog.constants,
        captureless: prog.captureless,
        globals: Globals::ReadOnly(prog.globals),
        limits,
        stack: &mut stack,
        stack_bytes: &mut stack_bytes,
        host: &mut host,
        work_remaining: Some(MO_LIMIT_SERVICE_WORK / 10),
        reductions_left: None,
        can_suspend: false,
        offload_blocking_io: false,
        offload_sim_calls: false,
        keep_running: None,
        trace: prog.trace,
        observer: None,
        pause_at_step: None,
        steps_done: 0,
        captured: None,
        inspect_target: None,
        inspected: None,
    };
    let ControlledOutcome::Returned(val) = ctx.run_controlled() else {
        return None;
    };
    let res_ty = fn_def.result_type;
    if file.types.get(res_ty).kind == TypeKind::Text {
        let mut out = String::from("{\"kind\":\"summary\",\"text\":");
        push_json_escaped(&mut out, val.as_text());
        out.push('}');
        return Some(out);
    }
    let mut out = String::new();
    encode_inspect_view_value(&file.types, res_ty, &val, &mut out).then_some(out)
}

#[must_use]
pub fn inspect_actor_state(
    image: &Image,
    service_idx: u32,
    encoded_state: &[u8],
) -> (String, Option<String>) {
    let prog = ProgramView::from_image(image);
    let Some(svc) = prog.file.services.get(service_idx as usize) else {
        return ("<missing>".to_string(), None);
    };
    let heap = Heap::new(service_limits().heap_size);
    let Ok(val) = decode_value(&heap, &prog.file.types, svc.state_type, encoded_state) else {
        return ("<unprintable>".to_string(), None);
    };
    let summary = value_print_bounded(&prog.file.types, svc.state_type, &val, true, 4096)
        .unwrap_or_else(|| "<unprintable>".to_string());
    let moldable = eval_actor_moldable_state(&prog, service_idx, &heap, &val);
    (summary, moldable)
}

fn shared_actor_thread_main(
    wire: &[u8],
    limits: Limits,
    actor_services: &[u32],
    initial_states: Vec<ExportedActorState>,
    rx: Receiver<ActorRuntimeMsg>,
    ready_tx: SyncSender<Result<(), String>>,
) {
    let file = match mo_bytecode::load(wire) {
        Ok(f) => f,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("actor bytecode load failed: {}", e.reason)));
            return;
        }
    };
    let image = match Image::init(file, limits) {
        Ok(img) => img,
        Err(boxed) => {
            let _ = ready_tx.send(Err(format!("actor image init failed: {}", boxed.1.reason)));
            return;
        }
    };
    let prog = ProgramView::from_image(&image);
    let mut actors: HashMap<u32, SharedActorSlot> = HashMap::with_capacity(actor_services.len());
    for &svc_idx in actor_services {
        if actors.contains_key(&svc_idx) {
            continue;
        }
        let mut actor = match LiveActorInner::open(&prog, svc_idx) {
            Ok(a) => a,
            Err(err) => {
                let _ = ready_tx.send(Err(err));
                return;
            }
        };
        let svc = &prog.file.services[svc_idx as usize];
        let name = prog
            .file
            .string(prog.file.modules[svc.module as usize].name)
            .to_string();
        let durable = crate::is_durable_actor_service(prog.file, svc_idx as usize);
        let mut schema_bytes = Vec::new();
        if write_schema(&prog.file.types, svc.state_type, &mut schema_bytes).is_err() {
            let _ = ready_tx.send(Err(format!("could not encode schema for actor {name}")));
            return;
        }
        let restored_bytes = initial_states
            .iter()
            .find(|s| s.name == name && s.schema_bytes == schema_bytes)
            .map(|s| s.state_bytes.clone());
        if let Some(saved) = restored_bytes
            && let Some(lp) = actor.loop_state.as_mut()
            && let Ok(val) = decode_value(&lp.heap, &prog.file.types, svc.state_type, &saved)
        {
            lp.state = val;
        }
        actors.insert(
            svc_idx,
            SharedActorSlot {
                actor,
                name,
                durable,
                schema_bytes,
                call_count: 0,
            },
        );
    }
    if ready_tx.send(Ok(())).is_err() {
        return;
    }

    while let Ok(msg) = rx.recv() {
        match msg {
            ActorRuntimeMsg::Call {
                descriptor,
                tool,
                encoded_args,
                cancel,
                reply,
            } => {
                if cancel.load(Ordering::Acquire) {
                    continue;
                }
                let res = match actors.get_mut(&descriptor) {
                    Some(slot) => {
                        let out =
                            handle_shared_actor_call(&prog, &mut slot.actor, tool, &encoded_args);
                        slot.call_count = slot.call_count.saturating_add(1);
                        out
                    }
                    None => ActorCallReply::Other(
                        "Actor call selected mismatched actor descriptor".to_string(),
                    ),
                };
                reply.send(res);
            }
            ActorRuntimeMsg::Inspect { reply } => {
                let mut keys: Vec<u32> = actors.keys().copied().collect();
                keys.sort_unstable();
                let mut out = Vec::with_capacity(keys.len());
                for desc in keys {
                    if let Some(slot) = actors.get(&desc) {
                        let svc = &prog.file.services[desc as usize];
                        let (running, state_summary) = match slot.actor.loop_state.as_ref() {
                            Some(lp) => (
                                lp.running,
                                value_print_bounded(
                                    &prog.file.types,
                                    svc.state_type,
                                    &lp.state,
                                    true,
                                    4096,
                                )
                                .unwrap_or_else(|| "<unprintable>".to_string()),
                            ),
                            None => (false, "<stopped>".to_string()),
                        };
                        let moldable_json = slot.actor.loop_state.as_ref().and_then(|lp| {
                            eval_actor_moldable_state(&prog, desc, &lp.heap, &lp.state)
                        });
                        out.push(ActorInspectInfo {
                            name: slot.name.clone(),
                            descriptor: desc,
                            durable: slot.durable,
                            running,
                            call_count: slot.call_count,
                            state_summary,
                            moldable_json,
                        });
                    }
                }
                let _ = reply.send(out);
            }
            ActorRuntimeMsg::ExportStates { reply } => {
                let mut keys: Vec<u32> = actors.keys().copied().collect();
                keys.sort_unstable();
                let mut out = Vec::new();
                for desc in keys {
                    if let Some(slot) = actors.get(&desc)
                        && let Some(lp) = slot.actor.loop_state.as_ref()
                        && lp.running
                    {
                        let svc = &prog.file.services[desc as usize];
                        let mut state_bytes = Vec::new();
                        if encode_value(
                            &prog.file.types,
                            svc.state_type,
                            &lp.state,
                            &mut state_bytes,
                        )
                        .is_ok()
                        {
                            out.push(ExportedActorState {
                                name: slot.name.clone(),
                                schema_bytes: slot.schema_bytes.clone(),
                                state_bytes,
                            });
                        }
                    }
                }
                let _ = reply.send(out);
            }
        }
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

fn handle_shared_actor_call(
    prog: &ProgramView<'_>,
    actor: &mut LiveActorInner,
    tool: u32,
    encoded_args: &[Vec<u8>],
) -> ActorCallReply {
    if !actor.is_running() {
        return ActorCallReply::Down;
    }
    actor.drain_pending(prog);
    if !actor.is_running() {
        return ActorCallReply::Down;
    }
    let file = prog.file;
    let service = &file.services[actor.descriptor as usize];
    let handler = &service.tools[tool as usize];
    let mut copied = Vec::with_capacity(handler.argument_types.len());
    let Some(lp) = actor.loop_state.as_ref() else {
        return ActorCallReply::Down;
    };
    for (i, &arg_ty) in handler.argument_types.iter().enumerate() {
        match decode_value(&lp.heap, &file.types, arg_ty, &encoded_args[i]) {
            Ok(v) => copied.push(v),
            Err(e) => {
                return ActorCallReply::CopyInFailed {
                    arg_idx: i,
                    refusal: e.refusal_message(),
                };
            }
        }
    }
    match execute_actor_tool(prog, actor, tool, &copied) {
        RawActorReply::Ok { value, result_type } => {
            let mut bytes = Vec::new();
            match encode_value(&file.types, result_type, &value, &mut bytes) {
                Ok(()) => ActorCallReply::Ok { bytes, result_type },
                Err(e) => ActorCallReply::CopyOutFailed(e.refusal_message()),
            }
        }
        RawActorReply::Down => ActorCallReply::Down,
        RawActorReply::Failed => ActorCallReply::Failed,
        RawActorReply::MemoryExceeded => ActorCallReply::MemoryExceeded,
        RawActorReply::Other(msg) => ActorCallReply::Other(msg),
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

fn decode_mutating_reply(
    caller_heap: &Heap,
    types: &mo_bytecode::types::TypeTable,
    handler_result_ty: u32,
    is_err: bool,
    bytes: &[u8],
    tool_name: &str,
) -> Result<Value, String> {
    let rdef = types.get(handler_result_ty);
    let is_result = rdef.kind == TypeKind::Choice
        && rdef
            .name
            .as_deref()
            .is_some_and(|n| n.starts_with("Result("));
    if is_result {
        if is_err {
            let err_ty = rdef
                .cases
                .get(1)
                .and_then(|c| c.fields.first())
                .map(|f| f.ty)
                .ok_or_else(|| {
                    format!("Actor reply copy-out: malformed error type; call {tool_name} executed")
                })?;
            let err_val = decode_value(caller_heap, types, err_ty, bytes).map_err(|e| {
                format!(
                    "Actor reply copy-out: {}; call {tool_name} executed",
                    e.refusal_message()
                )
            })?;
            caller_heap
                .make_case(types, handler_result_ty, 1, vec![err_val])
                .map_err(|_| "Actor reply copy-out: allocation failed".to_string())
        } else {
            let pair_ty = rdef
                .cases
                .first()
                .and_then(|c| c.fields.first())
                .map(|f| f.ty)
                .ok_or_else(|| {
                    format!("Actor reply copy-out: malformed ok type; call {tool_name} executed")
                })?;
            let reply_ty = types
                .get(pair_ty)
                .parameters
                .get(1)
                .copied()
                .ok_or_else(|| {
                    format!("Actor reply copy-out: malformed pair type; call {tool_name} executed")
                })?;
            let reply_val = decode_value(caller_heap, types, reply_ty, bytes).map_err(|e| {
                format!(
                    "Actor reply copy-out: {}; call {tool_name} executed",
                    e.refusal_message()
                )
            })?;
            let layout = types.find_tuple_layout(pair_ty).ok_or_else(|| {
                format!("Actor reply copy-out: missing pair layout; call {tool_name} executed")
            })?;
            let pair = caller_heap
                .construct(types, layout, vec![Value::Unit, reply_val])
                .map_err(|_| "Actor reply copy-out: allocation failed".to_string())?;
            caller_heap
                .make_case(types, handler_result_ty, 0, vec![pair])
                .map_err(|_| "Actor reply copy-out: allocation failed".to_string())
        }
    } else {
        if is_err {
            return Err(format!(
                "Actor reply copy-out: unexpected error variant; call {tool_name} executed"
            ));
        }
        let reply_ty = rdef.parameters.get(1).copied().ok_or_else(|| {
            format!("Actor reply copy-out: malformed pair type; call {tool_name} executed")
        })?;
        let reply_val = decode_value(caller_heap, types, reply_ty, bytes).map_err(|e| {
            format!(
                "Actor reply copy-out: {}; call {tool_name} executed",
                e.refusal_message()
            )
        })?;
        let layout = types.find_tuple_layout(handler_result_ty).ok_or_else(|| {
            format!("Actor reply copy-out: missing pair layout; call {tool_name} executed")
        })?;
        caller_heap
            .construct(types, layout, vec![Value::Unit, reply_val])
            .map_err(|_| "Actor reply copy-out: allocation failed".to_string())
    }
}

fn encode_remote_actor_args(
    file: &BytecodeFile,
    descriptor: u32,
    expected_descriptor: u32,
    tool: u32,
    args: &[Value],
) -> Result<(String, Vec<Vec<u8>>), String> {
    let service = &file.services[descriptor as usize];
    let handler = &service.tools[tool as usize];
    let tool_name = file.string(handler.name).to_string();
    if descriptor != expected_descriptor {
        return Err("Actor call selected mismatched actor descriptor".to_string());
    }

    let tool_args = &args[1..];
    let mut encoded_args = Vec::with_capacity(handler.argument_types.len());
    let mut message_bytes: u64 = LOG_RECORD_HEADER_BYTES as u64;
    for (i, &arg_ty) in handler.argument_types.iter().enumerate() {
        let mut bytes = Vec::new();
        if let Err(e) = encode_value(&file.types, arg_ty, &tool_args[i], &mut bytes) {
            let aname = file.string(handler.argument_names[i]);
            return Err(format!(
                "Actor argument {aname} copy-in: {}; nothing was queued or committed",
                e.refusal_message()
            ));
        }
        message_bytes += 4 + bytes.len() as u64;
        encoded_args.push(bytes);
    }
    if !handler.read_only && message_bytes > MO_LIMIT_SAVED_BYTES {
        return Err(format!(
            "Actor admission: aggregate message is {message_bytes} bytes, exceeding MO_LIMIT_SAVED_BYTES ({MO_LIMIT_SAVED_BYTES})"
        ));
    }
    Ok((tool_name, encoded_args))
}

pub(crate) fn decode_remote_actor_reply(
    file: &BytecodeFile,
    caller_heap: &Heap,
    descriptor: u32,
    tool: u32,
    result_type: u32,
    reply: ActorCallReply,
) -> Result<Value, String> {
    let service = &file.services[descriptor as usize];
    let handler = &service.tools[tool as usize];
    let tool_name = file.string(handler.name);
    match reply {
        ActorCallReply::Ok {
            bytes,
            result_type: _remote_result_type,
        } => {
            let copied_reply = decode_value(caller_heap, &file.types, handler.result_type, &bytes)
                .map_err(|e| {
                    format!(
                        "Actor reply copy-out: {}; call {tool_name} executed",
                        e.refusal_message()
                    )
                })?;
            caller_heap
                .make_case(&file.types, result_type, 0, vec![copied_reply])
                .map_err(|_| "Actor reply copy-out: allocation failed".to_string())
        }
        ActorCallReply::MutatingReply { is_err, bytes } => {
            let copied_reply = decode_mutating_reply(
                caller_heap,
                &file.types,
                handler.result_type,
                is_err,
                &bytes,
                tool_name,
            )?;
            caller_heap
                .make_case(&file.types, result_type, 0, vec![copied_reply])
                .map_err(|_| "Actor reply copy-out: allocation failed".to_string())
        }
        ActorCallReply::Down => make_sim_send_error(
            caller_heap,
            file,
            result_type,
            true,
            "Actor call: allocation failed while returning error".to_string(),
        ),
        ActorCallReply::Failed => make_sim_send_error(
            caller_heap,
            file,
            result_type,
            false,
            "Actor call: allocation failed while returning error".to_string(),
        ),
        ActorCallReply::MemoryExceeded => {
            Err("Actor admission refused; mailbox or memory full".to_string())
        }
        ActorCallReply::CopyInFailed { arg_idx, refusal } => {
            let aname = file.string(handler.argument_names[arg_idx]);
            Err(format!(
                "Actor argument {aname} copy-in: {refusal}; nothing was queued or committed"
            ))
        }
        ActorCallReply::CopyOutFailed(refusal) => Err(format!(
            "Actor reply copy-out: {refusal}; call {tool_name} executed"
        )),
        ActorCallReply::Other(msg) => Err(msg),
    }
}

pub(crate) struct PreparedAsyncSimSend {
    pub(crate) target: AsyncSimTarget,
    pub(crate) tool_name: String,
    pub(crate) encoded_args: Vec<Vec<u8>>,
}

pub(crate) fn prepare_async_sim_send(
    file: &BytecodeFile,
    sim_op: SimOpId,
    descriptor: u32,
    tool: u32,
    args: &[Value],
) -> Result<Option<PreparedAsyncSimSend>, String> {
    if sim_op != SimOpId::Send || args.is_empty() {
        return Ok(None);
    }
    let Some(handle) = args[0].as_capability().inner.downcast_ref::<SimHandle>() else {
        return Ok(None);
    };
    match handle {
        SimHandle::SharedActor {
            descriptor: actor_descriptor,
            runtime,
        } => {
            let (tool_name, encoded_args) =
                encode_remote_actor_args(file, descriptor, *actor_descriptor, tool, args)?;
            Ok(Some(PreparedAsyncSimSend {
                target: AsyncSimTarget::Shared {
                    descriptor,
                    runtime: Arc::clone(runtime),
                },
                tool_name,
                encoded_args,
            }))
        }
        SimHandle::ExternalActor {
            descriptor: actor_descriptor,
            backend,
        } => {
            let (tool_name, encoded_args) =
                encode_remote_actor_args(file, descriptor, *actor_descriptor, tool, args)?;
            Ok(Some(PreparedAsyncSimSend {
                target: AsyncSimTarget::External {
                    backend: Arc::clone(backend),
                },
                tool_name,
                encoded_args,
            }))
        }
        SimHandle::Simulation(_) | SimHandle::LiveActor(_) => Ok(None),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared remote actor call marshaling helper"
)]
fn call_remote_actor(
    file: &BytecodeFile,
    caller_heap: &Heap,
    sim_op: SimOpId,
    descriptor: u32,
    expected_descriptor: u32,
    tool: u32,
    result_type: u32,
    args: &[Value],
    dispatch: impl FnOnce(&str, Vec<Vec<u8>>) -> ActorCallReply,
) -> Result<Value, String> {
    debug_assert_eq!(sim_op, SimOpId::Send);
    let (tool_name, encoded_args) =
        encode_remote_actor_args(file, descriptor, expected_descriptor, tool, args)?;
    let reply = dispatch(&tool_name, encoded_args);
    decode_remote_actor_reply(file, caller_heap, descriptor, tool, result_type, reply)
}

fn make_sim_send_error(
    heap: &Heap,
    file: &BytecodeFile,
    result_type: u32,
    is_down: bool,
    alloc_msg: String,
) -> Result<Value, String> {
    let err_ty = file.types.get(result_type).cases[1].fields[0].ty;
    let err_tag = if is_down { 0 } else { 1 };
    let err_val = heap
        .make_case(&file.types, err_ty, err_tag, Vec::new())
        .map_err(|_| alloc_msg.clone())?;
    heap.make_case(&file.types, result_type, 1, vec![err_val])
        .map_err(|_| alloc_msg)
}

pub(crate) fn exec_sim(
    prog: &ProgramView<'_>,
    caller_heap: &Heap,
    sim_op: SimOpId,
    descriptor: u32,
    tool: u32,
    result_type: u32,
    args: &[Value],
) -> Result<Value, String> {
    let file = prog.file;
    if sim_op == SimOpId::Start {
        let start_time = args[0].as_time();
        let Ok(store) = SimStore::open() else {
            return Err("Simulation.start: MO_LIMIT_STORES (8) or store memory limit".to_string());
        };
        let mut inner = SimulationInner {
            descriptor,
            store,
            loop_state: None,
            time: ServiceTime {
                now: start_time,
                elapsed: 0,
            },
        };
        inner.open_and_drain(prog, SimOpId::Start)?;
        let handle = SimHandle::Simulation(RefCell::new(inner));
        return caller_heap
            .alloc_capability(Capability::Simulation, result_type, Rc::new(handle))
            .map_err(|_| "Simulation.start: handle allocation failed".to_string());
    }

    #[expect(
        clippy::expect_used,
        reason = "verified bytecode guarantees Simulation capability operand"
    )]
    let handle = args[0]
        .as_capability()
        .inner
        .downcast_ref::<SimHandle>()
        .expect("Simulation capability");

    match handle {
        SimHandle::LiveActor(cell) => {
            debug_assert_eq!(sim_op, SimOpId::Send);
            let mut actor = cell.borrow_mut();
            let service = &file.services[descriptor as usize];
            let handler = &service.tools[tool as usize];
            let tool_name = file.string(handler.name);
            if descriptor != actor.descriptor {
                return Err("Actor call selected mismatched actor descriptor".to_string());
            }

            if !actor.is_running() {
                return make_sim_send_error(
                    caller_heap,
                    file,
                    result_type,
                    true,
                    "Actor call: allocation failed while returning error".to_string(),
                );
            }

            actor.drain_pending(prog);
            if !actor.is_running() {
                return make_sim_send_error(
                    caller_heap,
                    file,
                    result_type,
                    true,
                    "Actor call: allocation failed while returning error".to_string(),
                );
            }

            let tool_args = &args[1..];
            let mut copied = Vec::with_capacity(handler.argument_types.len());
            let mut message_bytes: u64 = LOG_RECORD_HEADER_BYTES as u64;
            {
                let Some(lp) = actor.loop_state.as_ref() else {
                    return make_sim_send_error(
                        caller_heap,
                        file,
                        result_type,
                        true,
                        "Actor call: allocation failed while returning error".to_string(),
                    );
                };
                for (i, &arg_ty) in handler.argument_types.iter().enumerate() {
                    match copy_saved(&file.types, &lp.heap, arg_ty, &tool_args[i]) {
                        Ok((v, enc_len)) => {
                            copied.push(v);
                            message_bytes += 4 + enc_len as u64;
                        }
                        Err(e) => {
                            let aname = file.string(handler.argument_names[i]);
                            return Err(format!(
                                "Actor argument {aname} copy-in: {}; nothing was queued or committed",
                                e.refusal_message()
                            ));
                        }
                    }
                }
            }
            if !handler.read_only && message_bytes > MO_LIMIT_SAVED_BYTES {
                return Err(format!(
                    "Actor admission: aggregate message is {message_bytes} bytes, exceeding MO_LIMIT_SAVED_BYTES ({MO_LIMIT_SAVED_BYTES})"
                ));
            }
            let outcome = execute_actor_tool(prog, &mut actor, tool, &copied);
            drop(copied);
            match outcome {
                RawActorReply::Ok {
                    value: raw,
                    result_type: reply_ty,
                } => {
                    let (copied_reply, _) = copy_saved(&file.types, caller_heap, reply_ty, &raw)
                        .map_err(|e| {
                            format!(
                                "Actor reply copy-out: {}; call {tool_name} executed",
                                e.refusal_message()
                            )
                        })?;
                    caller_heap
                        .make_case(&file.types, result_type, 0, vec![copied_reply])
                        .map_err(|_| "Actor reply copy-out: allocation failed".to_string())
                }
                RawActorReply::Down => make_sim_send_error(
                    caller_heap,
                    file,
                    result_type,
                    true,
                    "Actor call: allocation failed while returning error".to_string(),
                ),
                RawActorReply::Failed => make_sim_send_error(
                    caller_heap,
                    file,
                    result_type,
                    false,
                    "Actor call: allocation failed while returning error".to_string(),
                ),
                RawActorReply::MemoryExceeded => {
                    Err("Actor admission refused; mailbox or memory full".to_string())
                }
                RawActorReply::Other(msg) => Err(msg),
            }
        }

        SimHandle::SharedActor {
            descriptor: actor_descriptor,
            runtime,
        } => call_remote_actor(
            file,
            caller_heap,
            sim_op,
            descriptor,
            *actor_descriptor,
            tool,
            result_type,
            args,
            |_, encoded_args| runtime.call(descriptor, tool, encoded_args),
        ),

        SimHandle::ExternalActor {
            descriptor: actor_descriptor,
            backend,
        } => call_remote_actor(
            file,
            caller_heap,
            sim_op,
            descriptor,
            *actor_descriptor,
            tool,
            result_type,
            args,
            |tool_name, encoded_args| backend.call(tool, tool_name, encoded_args),
        ),

        SimHandle::Simulation(cell) => {
            let mut sim = cell.borrow_mut();
            match sim_op {
                SimOpId::Start => unreachable!(),
                SimOpId::Send => {
                    let service = &file.services[descriptor as usize];
                    let handler = &service.tools[tool as usize];
                    let tool_name = file.string(handler.name);
                    if descriptor != sim.descriptor {
                        let sel_mod = file.string(file.modules[service.module as usize].name);
                        let act_mod = file.string(
                            file.modules[file.services[sim.descriptor as usize].module as usize]
                                .name,
                        );
                        return Err(format!(
                            "Simulation.send selected {sel_mod}.{tool_name}, but this simulation runs {act_mod}; nothing was queued or committed"
                        ));
                    }
                    if !sim.is_running() {
                        return make_sim_send_error(
                            caller_heap,
                            file,
                            result_type,
                            true,
                            "Simulation.send: allocation failed while returning ServiceDown; nothing was queued or committed".to_string(),
                        );
                    }
                    sim.drain_all(prog, SimOpId::Send, None)?;

                    let tool_args = &args[1..];
                    let mut copied = Vec::with_capacity(handler.argument_types.len());
                    let mut message_bytes: u64 = LOG_RECORD_HEADER_BYTES as u64;
                    {
                        let Some(lp) = sim.loop_state.as_ref() else {
                            return make_sim_send_error(
                                caller_heap,
                                file,
                                result_type,
                                true,
                                "Simulation.send: allocation failed while returning ServiceDown; nothing was queued or committed".to_string(),
                            );
                        };
                        for (i, &arg_ty) in handler.argument_types.iter().enumerate() {
                            match copy_saved(&file.types, &lp.heap, arg_ty, &tool_args[i]) {
                                Ok((v, enc_len)) => {
                                    copied.push(v);
                                    message_bytes += 4 + enc_len as u64;
                                }
                                Err(e) => {
                                    let aname = file.string(handler.argument_names[i]);
                                    return Err(format!(
                                        "Simulation argument {aname} copy-in: {}; nothing was queued or committed",
                                        e.refusal_message()
                                    ));
                                }
                            }
                        }
                    }
                    if !handler.read_only && message_bytes > MO_LIMIT_SAVED_BYTES {
                        return Err(format!(
                            "Simulation admission: aggregate saved message is {message_bytes} bytes, exceeding MO_LIMIT_SAVED_BYTES ({MO_LIMIT_SAVED_BYTES}); nothing was queued or committed; no handler ran"
                        ));
                    }
                    let sim_time = sim.time;
                    let Some(lp) = sim.loop_state.as_mut() else {
                        return make_sim_send_error(
                            caller_heap,
                            file,
                            result_type,
                            true,
                            "Simulation.send: allocation failed while returning ServiceDown; nothing was queued or committed".to_string(),
                        );
                    };
                    let enq_status = lp.enqueue(file, true, tool, &copied, sim_time);
                    drop(copied);
                    if enq_status == ServiceStatus::Memory {
                        return Err(
                            "Simulation admission refused; nothing was queued or committed; no handler ran".to_string(),
                        );
                    }
                    if enq_status != ServiceStatus::Ok {
                        return match enq_status {
                            ServiceStatus::Down => make_sim_send_error(
                                caller_heap,
                                file,
                                result_type,
                                true,
                                "Simulation.send: allocation failed while returning ServiceDown; nothing was queued or committed".to_string(),
                            ),
                            other => Err(format!("Simulation.send: {}", other.text())),
                        };
                    }

                    let Some((reply, copied_reply)) =
                        sim.drain_all(prog, SimOpId::Send, Some(caller_heap))?
                    else {
                        return Err("Simulation.send: tool call produced no reply".to_string());
                    };
                    match reply.status {
                        ServiceStatus::Ok => {
                            let Some(val) = copied_reply else {
                                return Err("Simulation.send: ok reply missing value".to_string());
                            };
                            let upd = if reply.updated {
                                "; its update was committed"
                            } else {
                                ""
                            };
                            caller_heap
                                .make_case(&file.types, result_type, 0, vec![val])
                                .map_err(|_| {
                                    format!(
                                        "Simulation reply copy-out: allocation; tool {tool_name} executed{upd}; no rollback or retry"
                                    )
                                })
                        }
                        ServiceStatus::Down => make_sim_send_error(
                            caller_heap,
                            file,
                            result_type,
                            true,
                            "Simulation.send: allocation failed while returning ServiceDown; nothing was queued or committed".to_string(),
                        ),
                        ServiceStatus::Defect | ServiceStatus::Work | ServiceStatus::Memory => {
                            make_sim_send_error(
                                caller_heap,
                                file,
                                result_type,
                                false,
                                format!(
                                    "Simulation.send: allocation failed while returning ToolFailed; tool {tool_name} failed and nothing was committed"
                                ),
                            )
                        }
                        other => Err(format!("Simulation.send: {}", other.text())),
                    }
                }
                SimOpId::Advance => {
                    let by = args[1].as_duration();
                    if by < 0
                        || i128::from(sim.time.now) + i128::from(by) > i128::from(MO_TIME_MAX_US)
                    {
                        return Err(
                            "Simulation.advance needs a nonnegative duration ending no later than year 9999".to_string(),
                        );
                    }
                    let until = sim.time.elapsed.saturating_add(by as u64);
                    let target = sim.time.now + by;
                    if sim.is_running() {
                        sim.drain_all(prog, SimOpId::Advance, None)?;
                        let (firings, _) = sim
                            .loop_state
                            .as_ref()
                            .map_or((0, 0), |lp| lp.deadlines(until));
                        if firings > MO_LIMIT_SIMULATION_TICKS {
                            return Err(format!(
                                "Simulation.advance: {firings} firings exceed MO_LIMIT_SIMULATION_TICKS ({MO_LIMIT_SIMULATION_TICKS}); no handler ran, the clock did not move and nothing was committed"
                            ));
                        }
                        loop {
                            let (count, next) = sim
                                .loop_state
                                .as_ref()
                                .map_or((0, 0), |lp| lp.deadlines(until));
                            if count == 0 {
                                break;
                            }
                            debug_assert!(next >= sim.time.elapsed);
                            sim.time.now += (next - sim.time.elapsed) as i64;
                            sim.time.elapsed = next;
                            sim.drain_all(prog, SimOpId::Advance, None)?;
                        }
                    }
                    sim.time = ServiceTime {
                        now: target,
                        elapsed: until,
                    };
                    Ok(Value::Unit)
                }
                SimOpId::Crash => {
                    sim.loop_state = None;
                    Ok(Value::Unit)
                }
                SimOpId::Restart => {
                    if sim.is_running() {
                        return Err(
                            "Simulation.restart needs a crashed or stopped service".to_string()
                        );
                    }
                    sim.open_and_drain(prog, SimOpId::Restart)?;
                    Ok(Value::Unit)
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
        AnchorExpectation, BYTECODE_FLAGS_SERVICES, BYTECODE_MAGIC, BYTECODE_MAJOR, BYTECODE_MINOR,
        ConstantDef, ConstantValue, DebugEntry, FunctionDef, FunctionKind, Header, LayoutDef,
        LayoutKind, ModuleDef, OPCODE_VARIABLE_SHIFT, ParamOwnership, ParameterDef, ServiceTimer,
        ServiceTool, TypeCase, TypeDef, TypeField,
    };
    use mo_def::Opcode;

    fn insn(op: Opcode, var_count: u32, operands: &[u32]) -> Vec<u32> {
        let mut words = Vec::with_capacity(1 + operands.len());
        words.push((var_count << OPCODE_VARIABLE_SHIFT) | u32::from(op.number()));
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

    fn make_service_image() -> Image {
        let mut tup = base_type(TypeKind::Tuple);
        tup.parameters = vec![0, 0];

        let mut sim_err = base_type(TypeKind::Choice);
        sim_err.name_idx = Some(9);
        sim_err.name = Some("SimulationError".into());
        sim_err.cases = vec![
            TypeCase {
                name_idx: 10,
                name: "ServiceDown".into(),
                fields: vec![],
                unnamed: false,
            },
            TypeCase {
                name_idx: 11,
                name: "ToolFailed".into(),
                fields: vec![],
                unnamed: false,
            },
        ];

        let make_res = |ok_ty: u32| {
            let mut r = base_type(TypeKind::Choice);
            r.name_idx = Some(12);
            r.name = Some("Result".into());
            r.has_fields = true;
            r.cases = vec![
                TypeCase {
                    name_idx: 13,
                    name: "Ok".into(),
                    fields: vec![TypeField {
                        name_idx: None,
                        name: None,
                        ty: ok_ty,
                    }],
                    unnamed: true,
                },
                TypeCase {
                    name_idx: 14,
                    name: "Error".into(),
                    fields: vec![TypeField {
                        name_idx: None,
                        name: None,
                        ty: 6,
                    }],
                    unnamed: true,
                },
            ];
            r
        };

        let mut sim_cap = base_type(TypeKind::Capability);
        sim_cap.capability = Some(Capability::Simulation);

        let mut get_reply = base_type(TypeKind::Record);
        get_reply.name_idx = Some(15);
        get_reply.name = Some("GetReply".into());
        get_reply.fields = vec![TypeField {
            name_idx: Some(16),
            name: Some("val".into()),
            ty: 0,
        }];
        get_reply.is_reference = true;
        get_reply.has_fields = true;

        let types = TypeTable::finish(
            vec![
                base_type(TypeKind::Int),
                base_type(TypeKind::Time),
                base_type(TypeKind::Duration),
                base_type(TypeKind::Unit),
                base_type(TypeKind::Text),
                tup,
                sim_err,
                make_res(5),
                make_res(10),
                sim_cap,
                get_reply,
            ],
            vec![
                LayoutDef {
                    kind: LayoutKind::Tuple,
                    ty: 5,
                    case_index: NO_INDEX,
                    function: NO_INDEX,
                    fields: vec![0, 0],
                },
                LayoutDef {
                    kind: LayoutKind::Record,
                    ty: 10,
                    case_index: NO_INDEX,
                    function: NO_INDEX,
                    fields: vec![0],
                },
            ],
        )
        .unwrap();

        let constants = vec![
            ConstantDef {
                ty: 0,
                value: ConstantValue::Immediate64(10i64.to_le_bytes()),
            },
            ConstantDef {
                ty: 0,
                value: ConstantValue::Immediate64(1i64.to_le_bytes()),
            },
            ConstantDef {
                ty: 2,
                value: ConstantValue::Immediate64(1_000_000i64.to_le_bytes()),
            },
            ConstantDef {
                ty: 4,
                value: ConstantValue::Text(6),
            },
        ];

        let mut c0 = Vec::new();
        c0.extend(insn(Opcode::Const, 0, &[0, 0]));
        c0.extend(insn(Opcode::Ret, 0, &[0]));
        let f_start = FunctionDef {
            name: 1,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![],
            result_type: 0,
            capture_types: vec![],
            register_types: vec![0],
            code: c0,
        };

        let mut c1 = Vec::new();
        c1.extend(insn(Opcode::AddInt, 0, &[3, 0, 2]));
        c1.extend(insn(Opcode::Construct, 2, &[4, 0, 3, 3]));
        c1.extend(insn(Opcode::Ret, 0, &[4]));
        let f_add = FunctionDef {
            name: 2,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![
                ParameterDef {
                    ty: 0,
                    ownership: ParamOwnership::Owned,
                },
                ParameterDef {
                    ty: 1,
                    ownership: ParamOwnership::Owned,
                },
                ParameterDef {
                    ty: 0,
                    ownership: ParamOwnership::Owned,
                },
            ],
            result_type: 5,
            capture_types: vec![],
            register_types: vec![0, 1, 0, 0, 5],
            code: c1,
        };

        let mut c2 = Vec::new();
        c2.extend(insn(Opcode::Construct, 1, &[2, 1, 0]));
        c2.extend(insn(Opcode::Ret, 0, &[2]));
        let f_get = FunctionDef {
            name: 3,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![
                ParameterDef {
                    ty: 0,
                    ownership: ParamOwnership::Owned,
                },
                ParameterDef {
                    ty: 1,
                    ownership: ParamOwnership::Owned,
                },
            ],
            result_type: 10,
            capture_types: vec![],
            register_types: vec![0, 1, 10],
            code: c2,
        };

        let mut c3 = Vec::new();
        c3.extend(insn(Opcode::Const, 0, &[2, 3]));
        c3.extend(insn(Opcode::Stop, 0, &[2]));
        let f_boom = FunctionDef {
            name: 4,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![
                ParameterDef {
                    ty: 0,
                    ownership: ParamOwnership::Owned,
                },
                ParameterDef {
                    ty: 1,
                    ownership: ParamOwnership::Owned,
                },
            ],
            result_type: 5,
            capture_types: vec![],
            register_types: vec![0, 1, 4],
            code: c3,
        };

        let mut c4 = Vec::new();
        c4.extend(insn(Opcode::Const, 0, &[0, 2]));
        c4.extend(insn(Opcode::Ret, 0, &[0]));
        let f_interval = FunctionDef {
            name: 5,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![],
            result_type: 2,
            capture_types: vec![],
            register_types: vec![2],
            code: c4,
        };

        let mut c5 = Vec::new();
        c5.extend(insn(Opcode::Const, 0, &[2, 1]));
        c5.extend(insn(Opcode::AddInt, 0, &[3, 0, 2]));
        c5.extend(insn(Opcode::Ret, 0, &[3]));
        let f_tick = FunctionDef {
            name: 5,
            module: 0,
            kind: FunctionKind::Function,
            spec_code: false,
            parameters: vec![
                ParameterDef {
                    ty: 0,
                    ownership: ParamOwnership::Owned,
                },
                ParameterDef {
                    ty: 1,
                    ownership: ParamOwnership::Owned,
                },
            ],
            result_type: 0,
            capture_types: vec![],
            register_types: vec![0, 1, 0, 0],
            code: c5,
        };

        let functions = vec![f_start, f_add, f_get, f_boom, f_interval, f_tick];
        let debug = vec![
            DebugEntry {
                spans: vec![],
                names: vec![],
                text: NO_INDEX,
                file: NO_INDEX,
                start: 0,
                end: 0,
                subject: NO_INDEX,
                expectation: AnchorExpectation::NotAnchor,
                lines: vec![],
            };
            functions.len()
        ];

        let service = ServiceDef {
            module: 0,
            state_type: 0,
            start: 0,
            token_env: 7,
            tools: vec![
                ServiceTool {
                    name: 2,
                    function: 1,
                    read_only: false,
                    argument_types: vec![0],
                    result_type: 5,
                    description: 0,
                    argument_names: vec![8],
                },
                ServiceTool {
                    name: 3,
                    function: 2,
                    read_only: true,
                    argument_types: vec![],
                    result_type: 10,
                    description: 0,
                    argument_names: vec![],
                },
                ServiceTool {
                    name: 4,
                    function: 3,
                    read_only: false,
                    argument_types: vec![],
                    result_type: 5,
                    description: 0,
                    argument_names: vec![],
                },
            ],
            timers: vec![ServiceTimer {
                function: 5,
                interval: 4,
            }],
            shapes: vec![mo_bytecode::ServiceShape {
                ty: 10,
                is_struct: true,
                unnamed: Vec::new(),
            }],
        };

        let file = BytecodeFile {
            header: Header {
                magic: BYTECODE_MAGIC,
                major: BYTECODE_MAJOR,
                minor: BYTECODE_MINOR,
                flags: BYTECODE_FLAGS_SERVICES,
                checksum: 0,
            },
            program_checksum: 0x1234_5678,
            strings: vec![
                "Counter".into(),
                "start".into(),
                "add".into(),
                "get".into(),
                "boom".into(),
                "tick".into(),
                "kaboom".into(),
                "COUNTER_TOKEN".into(),
                "delta".into(),
                "SimulationError".into(),
                "ServiceDown".into(),
                "ToolFailed".into(),
                "Result".into(),
                "Ok".into(),
                "Error".into(),
                "GetReply".into(),
                "val".into(),
            ],
            types,
            constants,
            globals: vec![],
            init: vec![],
            code_offsets: vec![0; functions.len()],
            functions,
            modules: vec![ModuleDef {
                name: 0,
                types: vec![],
                functions: vec![0, 1, 2, 3, 4, 5],
                globals: vec![],
                capability_mask: mo_bytecode::CAPABILITY_MASK_ALL,
            }],
            files: vec![],
            debug,
            services: vec![service],
        };
        let verified = mo_bytecode::verify_file(&file).expect("verify service file");
        Image::init(verified, Limits::default()).unwrap()
    }

    #[test]
    fn simulation_lifecycle_timers_durability_crash_restart_and_supervisor() {
        let image = make_service_image();
        let prog = ProgramView::from_image(&image);
        let heap = Heap::new(16 << 20);

        let sim = exec_sim(&prog, &heap, SimOpId::Start, 0, 0, 9, &[Value::Time(0)]).unwrap();
        let g0 = exec_sim(
            &prog,
            &heap,
            SimOpId::Send,
            0,
            1,
            8,
            std::slice::from_ref(&sim),
        )
        .unwrap();
        let g0_rec = heap.extract_case_field(&image.file.types, 8, &g0, 0, 0);
        assert_eq!(heap.extract_field(&g0_rec, 0).as_int(), 11);

        let a1 = exec_sim(
            &prog,
            &heap,
            SimOpId::Send,
            0,
            0,
            7,
            &[sim.clone(), Value::Int(5)],
        )
        .unwrap();
        let tup = heap.extract_case_field(&image.file.types, 7, &a1, 0, 0);
        assert_eq!(heap.extract_field(&tup, 0).as_int(), 16);

        exec_sim(
            &prog,
            &heap,
            SimOpId::Advance,
            0,
            0,
            3,
            &[sim.clone(), Value::Duration(3_000_000)],
        )
        .unwrap();
        let g1 = exec_sim(
            &prog,
            &heap,
            SimOpId::Send,
            0,
            1,
            8,
            std::slice::from_ref(&sim),
        )
        .unwrap();
        let g1_rec = heap.extract_case_field(&image.file.types, 8, &g1, 0, 0);
        assert_eq!(heap.extract_field(&g1_rec, 0).as_int(), 19);

        assert!(
            exec_sim(
                &prog,
                &heap,
                SimOpId::Advance,
                0,
                0,
                3,
                &[sim.clone(), Value::Duration(-1)]
            )
            .is_err()
        );
        assert_eq!(
            exec_sim(
                &prog,
                &heap,
                SimOpId::Restart,
                0,
                0,
                3,
                std::slice::from_ref(&sim)
            )
            .err()
            .as_deref(),
            Some("Simulation.restart needs a crashed or stopped service")
        );

        exec_sim(
            &prog,
            &heap,
            SimOpId::Crash,
            0,
            0,
            3,
            std::slice::from_ref(&sim),
        )
        .unwrap();
        let down = exec_sim(
            &prog,
            &heap,
            SimOpId::Send,
            0,
            1,
            8,
            std::slice::from_ref(&sim),
        )
        .unwrap();
        assert_eq!(down.as_tag(), 1);
        let err_val = heap.extract_case_field(&image.file.types, 8, &down, 1, 0);
        assert_eq!(err_val.as_tag(), 0);

        exec_sim(
            &prog,
            &heap,
            SimOpId::Restart,
            0,
            0,
            3,
            std::slice::from_ref(&sim),
        )
        .unwrap();
        let g2 = exec_sim(
            &prog,
            &heap,
            SimOpId::Send,
            0,
            1,
            8,
            std::slice::from_ref(&sim),
        )
        .unwrap();
        let g2_rec = heap.extract_case_field(&image.file.types, 8, &g2, 0, 0);
        assert_eq!(heap.extract_field(&g2_rec, 0).as_int(), 20);

        for _ in 0..15 {
            let r = exec_sim(
                &prog,
                &heap,
                SimOpId::Send,
                0,
                2,
                7,
                std::slice::from_ref(&sim),
            )
            .unwrap();
            assert_eq!(r.as_tag(), 1);
            let e = heap.extract_case_field(&image.file.types, 7, &r, 1, 0);
            assert_eq!(e.as_tag(), 1);
        }
        let stopped = exec_sim(
            &prog,
            &heap,
            SimOpId::Send,
            0,
            1,
            8,
            std::slice::from_ref(&sim),
        )
        .unwrap();
        assert_eq!(stopped.as_tag(), 1);
        assert_eq!(
            heap.extract_case_field(&image.file.types, 8, &stopped, 1, 0)
                .as_tag(),
            0
        );
        drop(sim);

        let mut sims = Vec::new();
        for _ in 0..MO_LIMIT_STORES {
            sims.push(exec_sim(&prog, &heap, SimOpId::Start, 0, 0, 9, &[Value::Time(0)]).unwrap());
        }
        assert_eq!(
            exec_sim(&prog, &heap, SimOpId::Start, 0, 0, 9, &[Value::Time(0)])
                .err()
                .as_deref(),
            Some("Simulation.start: MO_LIMIT_STORES (8) or store memory limit")
        );
        sims.clear();
        let _reopened = exec_sim(&prog, &heap, SimOpId::Start, 0, 0, 9, &[Value::Time(0)]).unwrap();
    }

    #[test]
    fn encode_inspect_view_variants_and_remote_actor_error_paths() {
        let mut s = String::new();
        push_json_escaped(&mut s, "a\"b\\c\nd\re\tf\x01");
        assert_eq!(s, "\"a\\\"b\\\\c\\nd\\re\\tf\\u0001\"");

        let mut base = TypeDef {
            kind: TypeKind::Text,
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
        };
        let text_ty = 0u32;
        let mut list_text = base.clone();
        list_text.kind = TypeKind::List;
        list_text.parameters = vec![text_ty];
        let list_text_ty = 1u32;
        let mut list_list_text = base.clone();
        list_list_text.kind = TypeKind::List;
        list_list_text.parameters = vec![list_text_ty];
        let list_list_text_ty = 2u32;
        let mut pair_text = base.clone();
        pair_text.kind = TypeKind::Tuple;
        pair_text.parameters = vec![text_ty, text_ty];
        let pair_text_ty = 3u32;
        let mut list_pair = base.clone();
        list_pair.kind = TypeKind::List;
        list_pair.parameters = vec![pair_text_ty];
        let list_pair_ty = 4u32;
        let view_ty = 5u32;
        let mut list_view = base.clone();
        list_view.kind = TypeKind::List;
        list_view.parameters = vec![view_ty];
        let list_view_ty = 6u32;

        let tf = |ty: u32| TypeField {
            name_idx: None,
            name: None,
            ty,
        };
        let mut view = base.clone();
        view.kind = TypeKind::Choice;
        view.name = Some("InspectView".to_string());
        view.cases = vec![
            TypeCase {
                name_idx: 0,
                name: "Summary".to_string(),
                fields: vec![tf(text_ty)],
                unnamed: true,
            },
            TypeCase {
                name_idx: 0,
                name: "Table".to_string(),
                fields: vec![tf(text_ty), tf(list_text_ty), tf(list_list_text_ty)],
                unnamed: true,
            },
            TypeCase {
                name_idx: 0,
                name: "Tree".to_string(),
                fields: vec![tf(text_ty), tf(list_view_ty)],
                unnamed: true,
            },
            TypeCase {
                name_idx: 0,
                name: "KeyValues".to_string(),
                fields: vec![tf(text_ty), tf(list_pair_ty)],
                unnamed: true,
            },
            TypeCase {
                name_idx: 0,
                name: "Diff".to_string(),
                fields: vec![tf(text_ty), tf(text_ty)],
                unnamed: true,
            },
            TypeCase {
                name_idx: 0,
                name: "Unknown".to_string(),
                fields: Vec::new(),
                unnamed: false,
            },
        ];
        base.kind = TypeKind::Text;

        let layouts = vec![
            LayoutDef {
                kind: LayoutKind::Tuple,
                ty: pair_text_ty,
                case_index: NO_INDEX,
                function: NO_INDEX,
                fields: vec![text_ty, text_ty],
            },
            LayoutDef {
                kind: LayoutKind::Case,
                ty: view_ty,
                case_index: 1,
                function: NO_INDEX,
                fields: vec![text_ty, list_text_ty, list_list_text_ty],
            },
            LayoutDef {
                kind: LayoutKind::Case,
                ty: view_ty,
                case_index: 2,
                function: NO_INDEX,
                fields: vec![text_ty, list_view_ty],
            },
            LayoutDef {
                kind: LayoutKind::Case,
                ty: view_ty,
                case_index: 3,
                function: NO_INDEX,
                fields: vec![text_ty, list_pair_ty],
            },
            LayoutDef {
                kind: LayoutKind::Case,
                ty: view_ty,
                case_index: 4,
                function: NO_INDEX,
                fields: vec![text_ty, text_ty],
            },
        ];
        let table = TypeTable::finish(
            vec![
                base,
                list_text,
                list_list_text,
                pair_text,
                list_pair,
                view,
                list_view,
            ],
            layouts,
        )
        .expect("type table");
        let heap = Heap::new(1024 * 1024);

        let t_hi = heap.alloc_text("hi".into()).expect("t");
        let t_a = heap.alloc_text("a".into()).expect("t");
        let t_b = heap.alloc_text("b".into()).expect("t");

        let summary = heap
            .make_case(&table, view_ty, 0, vec![t_hi.clone()])
            .expect("summary");
        let mut out = String::new();
        assert!(encode_inspect_view_value(
            &table, view_ty, &summary, &mut out
        ));
        assert_eq!(out, r#"{"kind":"summary","text":"hi"}"#);

        let cols = heap
            .alloc_list(VecDeque::from([t_a.clone(), t_b.clone()]))
            .expect("cols");
        let row = heap
            .alloc_list(VecDeque::from([t_hi.clone(), t_a.clone()]))
            .expect("row");
        let rows = heap.alloc_list(VecDeque::from([row])).expect("rows");
        let tbl = heap
            .make_case(&table, view_ty, 1, vec![t_hi.clone(), cols, rows])
            .expect("table");
        out.clear();
        assert!(encode_inspect_view_value(&table, view_ty, &tbl, &mut out));
        assert!(out.contains(r#""kind":"table""#) && out.contains(r#""columns":["a","b"]"#));

        let children = heap
            .alloc_list(VecDeque::from([summary.clone()]))
            .expect("children");
        let tree = heap
            .make_case(&table, view_ty, 2, vec![t_a.clone(), children])
            .expect("tree");
        out.clear();
        assert!(encode_inspect_view_value(&table, view_ty, &tree, &mut out));
        assert!(out.contains(r#""kind":"tree""#) && out.contains(r#""kind":"summary""#));

        let pair = heap
            .construct(&table, 0, vec![t_a.clone(), t_b.clone()])
            .expect("pair");
        let pairs = heap.alloc_list(VecDeque::from([pair])).expect("pairs");
        let kvs = heap
            .make_case(&table, view_ty, 3, vec![t_hi.clone(), pairs])
            .expect("kvs");
        out.clear();
        assert!(encode_inspect_view_value(&table, view_ty, &kvs, &mut out));
        assert!(out.contains(r#""kind":"key_values""#) && out.contains(r#"["a","b"]"#));

        let diff = heap
            .make_case(&table, view_ty, 4, vec![t_a.clone(), t_b.clone()])
            .expect("diff");
        out.clear();
        assert!(encode_inspect_view_value(&table, view_ty, &diff, &mut out));
        assert_eq!(out, r#"{"kind":"diff","before":"a","after":"b"}"#);

        let unk = heap.make_case(&table, view_ty, 5, Vec::new()).expect("unk");
        assert!(!encode_inspect_view_value(&table, view_ty, &unk, &mut out));
        assert!(!encode_inspect_view_value(&table, text_ty, &t_hi, &mut out));

        let image = make_service_image();
        assert_eq!(inspect_actor_state(&image, 99, &[]).0, "<missing>");
        assert_eq!(
            inspect_actor_state(&image, 0, &[0xff, 0xff]).0,
            "<unprintable>"
        );
        let mut enc_state = Vec::new();
        encode_value(&image.file.types, 0, &Value::Int(42), &mut enc_state).expect("encode");
        assert_eq!(inspect_actor_state(&image, 0, &enc_state).0, "42");

        let dummy_cap = heap
            .alloc_capability(Capability::Console, 0, Rc::new(1u32))
            .expect("cap");
        let args = [dummy_cap];
        assert!(
            call_remote_actor(
                &image.file,
                &heap,
                SimOpId::Send,
                0,
                1,
                1,
                8,
                &args,
                |_, _| ActorCallReply::Down
            )
            .is_err()
        );
        for (reply, expect_err) in [
            (ActorCallReply::Down, false),
            (ActorCallReply::Failed, false),
            (ActorCallReply::MemoryExceeded, true),
            (
                ActorCallReply::CopyInFailed {
                    arg_idx: 0,
                    refusal: "bad",
                },
                true,
            ),
            (ActorCallReply::CopyOutFailed("bad"), true),
            (ActorCallReply::Other("boom".to_string()), true),
        ] {
            let res = call_remote_actor(
                &image.file,
                &heap,
                SimOpId::Send,
                0,
                0,
                0,
                7,
                &[Value::Unit, Value::Int(1)],
                |_, _| reply,
            );
            assert_eq!(res.is_err(), expect_err);
        }

        let mut ok_reply_bytes = Vec::new();
        encode_value(&image.file.types, 0, &Value::Int(77), &mut ok_reply_bytes)
            .expect("encode mutating ok reply");
        let tuple_res = call_remote_actor(
            &image.file,
            &heap,
            SimOpId::Send,
            0,
            0,
            0,
            7,
            &[Value::Unit, Value::Int(1)],
            |tool_name, _| {
                assert_eq!(tool_name, "add");
                ActorCallReply::MutatingReply {
                    is_err: false,
                    bytes: ok_reply_bytes.clone(),
                }
            },
        )
        .expect("mutating tuple reply decodes without state bytes");
        let pair_val = heap.extract_case_field(&image.file.types, 7, &tuple_res, 0, 0);
        assert_eq!(heap.extract_field(&pair_val, 1).as_int(), 77);

        let err_on_tuple = call_remote_actor(
            &image.file,
            &heap,
            SimOpId::Send,
            0,
            0,
            0,
            7,
            &[Value::Unit, Value::Int(1)],
            |_, _| ActorCallReply::MutatingReply {
                is_err: true,
                bytes: ok_reply_bytes.clone(),
            },
        );
        assert!(err_on_tuple.is_err());

        let mut res_pair = base_type(TypeKind::Tuple);
        res_pair.parameters = vec![1, 0];
        let mut res_choice = base_type(TypeKind::Choice);
        res_choice.name = Some("Result((Text, Int), Text)".into());
        res_choice.has_fields = true;
        res_choice.cases = vec![
            TypeCase {
                name_idx: 0,
                name: "Ok".into(),
                fields: vec![TypeField {
                    name_idx: None,
                    name: None,
                    ty: 2,
                }],
                unnamed: true,
            },
            TypeCase {
                name_idx: 1,
                name: "Error".into(),
                fields: vec![TypeField {
                    name_idx: None,
                    name: None,
                    ty: 1,
                }],
                unnamed: true,
            },
        ];
        let res_table = TypeTable::finish(
            vec![
                base_type(TypeKind::Int),
                base_type(TypeKind::Text),
                res_pair,
                res_choice,
            ],
            vec![
                LayoutDef {
                    kind: LayoutKind::Tuple,
                    ty: 2,
                    case_index: NO_INDEX,
                    function: NO_INDEX,
                    fields: vec![1, 0],
                },
                LayoutDef {
                    kind: LayoutKind::Case,
                    ty: 3,
                    case_index: 0,
                    function: NO_INDEX,
                    fields: vec![2],
                },
                LayoutDef {
                    kind: LayoutKind::Case,
                    ty: 3,
                    case_index: 1,
                    function: NO_INDEX,
                    fields: vec![1],
                },
            ],
        )
        .expect("res_table");
        let mut pub_ok = Vec::new();
        encode_value(&res_table, 0, &Value::Int(99), &mut pub_ok).expect("pub ok");
        let decoded_ok = decode_mutating_reply(&heap, &res_table, 3, false, &pub_ok, "submit")
            .expect("decode result ok mutating reply");
        assert_eq!(decoded_ok.as_tag(), 0);
        let decoded_pair = heap.extract_case_field(&res_table, 3, &decoded_ok, 0, 0);
        assert_eq!(heap.extract_field(&decoded_pair, 1).as_int(), 99);

        let err_text = heap.alloc_text("full".to_string()).expect("err text");
        let mut pub_err = Vec::new();
        encode_value(&res_table, 1, &err_text, &mut pub_err).expect("pub err");
        let decoded_err = decode_mutating_reply(&heap, &res_table, 3, true, &pub_err, "submit")
            .expect("decode result err mutating reply");
        assert_eq!(decoded_err.as_tag(), 1);
        let err_inner = heap.extract_case_field(&res_table, 3, &decoded_err, 1, 0);
        assert_eq!(value_print(&res_table, 1, &err_inner), "full");
    }
}
