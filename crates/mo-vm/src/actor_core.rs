use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};

use mo_bytecode::{BytecodeFile, FNV_OFFSET, NO_INDEX, ServiceDef, TypeKind, fnv1a};
use mo_def::limits::{
    MO_DEFAULT_CALL_DEPTH, MO_DEFAULT_STACK_SIZE, MO_LIMIT_BYTECODE_PARAMETERS,
    MO_LIMIT_SAVED_BYTES, MO_LIMIT_SERVICE_FAILURE_WINDOW_US, MO_LIMIT_SERVICE_FAILURES,
    MO_LIMIT_SERVICE_MAILBOX, MO_LIMIT_SERVICE_MESSAGE_MEMORY, MO_LIMIT_SERVICE_RESTART_WINDOW_US,
    MO_LIMIT_SERVICE_RESTARTS, MO_LIMIT_SERVICE_SNAPSHOT_MESSAGES, MO_LIMIT_SERVICE_WORK,
    MO_TIME_MAX_US, MO_TIME_MIN_US,
};
use mo_heap::saved::{SavedError, decode_value, encode_value, encode_value_unshared};
use mo_heap::{Heap, Value};
use mo_host::HostContext;

use crate::{
    ControlledOutcome, Defect, ExecCtx, Globals, Image, Limits, VmStack, frame_size_bytes,
};

pub const LOG_RECORD_HEADER_BYTES: usize = 25;
pub const LOG_RECORD_LENGTH_BYTES: usize = 4;
pub const LOG_RECORD_MAX_ARGUMENTS: usize = (MO_LIMIT_BYTECODE_PARAMETERS - 2) as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogRecordHeader {
    pub state_checksum: u64,
    pub arrival: i64,
    pub handler: u32,
    pub count: u32,
    pub timer: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRecord<'a> {
    pub header: LogRecordHeader,
    pub arguments: Vec<&'a [u8]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRecordMetadata {
    pub header: LogRecordHeader,
    pub argument_bytes: Vec<u32>,
}

fn read_u32_le(bytes: &[u8], pos: &mut usize) -> Option<u32> {
    let end = pos.checked_add(4)?;
    let slice = bytes.get(*pos..end)?;
    *pos = end;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_i64_le(bytes: &[u8], pos: &mut usize) -> Option<i64> {
    let end = pos.checked_add(8)?;
    let slice = bytes.get(*pos..end)?;
    *pos = end;
    Some(i64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn read_u64_le(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let end = pos.checked_add(8)?;
    let slice = bytes.get(*pos..end)?;
    *pos = end;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[must_use]
pub fn write_log_record(header: &LogRecordHeader, arguments: &[&[u8]]) -> Option<Vec<u8>> {
    if arguments.len() != header.count as usize || arguments.len() > LOG_RECORD_MAX_ARGUMENTS {
        return None;
    }
    let mut total = LOG_RECORD_HEADER_BYTES;
    for arg in arguments {
        total = total.checked_add(4)?.checked_add(arg.len())?;
    }
    if total as u64 > MO_LIMIT_SAVED_BYTES {
        return None;
    }
    let mut out = Vec::with_capacity(total);
    out.push(u8::from(header.timer));
    out.extend_from_slice(&header.handler.to_le_bytes());
    out.extend_from_slice(&header.arrival.to_le_bytes());
    out.extend_from_slice(&header.count.to_le_bytes());
    out.extend_from_slice(&header.state_checksum.to_le_bytes());
    for arg in arguments {
        let len = u32::try_from(arg.len()).ok()?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(arg);
    }
    Some(out)
}

#[must_use]
pub fn read_log_record_header(bytes: &[u8], pos: &mut usize) -> Option<LogRecordHeader> {
    let start = *pos;
    let timer_byte = *bytes.get(*pos)?;
    if timer_byte > 1 {
        return None;
    }
    *pos += 1;
    let Some(handler) = read_u32_le(bytes, pos) else {
        *pos = start;
        return None;
    };
    let Some(arrival) = read_i64_le(bytes, pos) else {
        *pos = start;
        return None;
    };
    let Some(count) = read_u32_le(bytes, pos) else {
        *pos = start;
        return None;
    };
    let Some(state_checksum) = read_u64_le(bytes, pos) else {
        *pos = start;
        return None;
    };
    Some(LogRecordHeader {
        state_checksum,
        arrival,
        handler,
        count,
        timer: timer_byte != 0,
    })
}

#[must_use]
pub fn read_log_record(bytes: &[u8]) -> Option<LogRecord<'_>> {
    if bytes.len() < LOG_RECORD_HEADER_BYTES || bytes.len() as u64 > MO_LIMIT_SAVED_BYTES {
        return None;
    }
    let mut pos = 0usize;
    let header = read_log_record_header(bytes, &mut pos)?;
    if header.count as usize > LOG_RECORD_MAX_ARGUMENTS {
        return None;
    }
    let mut arguments = Vec::with_capacity(header.count as usize);
    for _ in 0..header.count {
        let len = read_u32_le(bytes, &mut pos)? as usize;
        let slice = bytes.get(pos..pos.checked_add(len)?)?;
        pos += len;
        arguments.push(slice);
    }
    if pos != bytes.len() {
        return None;
    }
    Some(LogRecord { header, arguments })
}

#[must_use]
pub fn walk_log_record<F>(length: usize, mut read_at: F) -> Option<LogRecordMetadata>
where
    F: FnMut(usize, &mut [u8]) -> bool,
{
    if length < LOG_RECORD_HEADER_BYTES {
        return None;
    }
    let mut hbuf = [0u8; LOG_RECORD_HEADER_BYTES];
    if !read_at(0, &mut hbuf) {
        return None;
    }
    let mut hpos = 0usize;
    let header = read_log_record_header(&hbuf, &mut hpos)?;
    if header.count as usize > LOG_RECORD_MAX_ARGUMENTS {
        return None;
    }
    let mut argument_bytes = Vec::with_capacity(header.count as usize);
    let mut offset = LOG_RECORD_HEADER_BYTES;
    for _ in 0..header.count {
        if length - offset < 4 {
            return None;
        }
        let mut prefix = [0u8; 4];
        if !read_at(offset, &mut prefix) {
            return None;
        }
        offset += 4;
        let n = u32::from_le_bytes(prefix);
        if (n as usize) > length - offset {
            return None;
        }
        offset += n as usize;
        argument_bytes.push(n);
    }
    if offset != length {
        return None;
    }
    Some(LogRecordMetadata {
        header,
        argument_bytes,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StoreRecordKind {
    State = 1,
    Log = 2,
}

#[derive(Clone)]
pub struct StoreRecord {
    pub kind: StoreRecordKind,
    pub sequence: u64,
    pub image: u64,
    pub bytes: Vec<u8>,
}

pub trait ActorStore {
    fn save_snapshot(&mut self, seq: u64, image: u64, bytes: Vec<u8>) -> bool;
    fn append_log(&mut self, seq: u64, image: u64, bytes: Vec<u8>) -> bool;
    fn load_records(&self) -> Vec<StoreRecord>;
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

#[must_use]
pub fn service_limits() -> Limits {
    Limits {
        stack_size: MO_DEFAULT_STACK_SIZE as usize,
        call_depth: MO_DEFAULT_CALL_DEPTH as u32,
        heap_size: (MO_LIMIT_SERVICE_MESSAGE_MEMORY - MO_DEFAULT_STACK_SIZE) as usize,
    }
}

#[must_use]
pub fn image_key(file: &BytecodeFile, descriptor: u32) -> u64 {
    file.program_checksum ^ (u64::from(descriptor) << 32)
}

#[must_use]
pub fn state_checksum(encoded: &[u8]) -> u64 {
    fnv1a(FNV_OFFSET, encoded)
}

#[must_use]
pub const fn should_snapshot(sequence: u64, snapshot_sequence: u64) -> bool {
    sequence.saturating_sub(snapshot_sequence) >= MO_LIMIT_SERVICE_SNAPSHOT_MESSAGES
}

#[must_use]
pub fn advance_timer_due(next_due_us: u64, interval_us: u64, elapsed_us: u64) -> u64 {
    if elapsed_us < next_due_us || interval_us == 0 {
        return next_due_us;
    }
    let diff = u128::from(elapsed_us) - u128::from(next_due_us);
    let interval = u128::from(interval_us);
    let steps = diff / interval + 1;
    let next = u128::from(next_due_us) + steps * interval;
    u64::try_from(next).unwrap_or(u64::MAX)
}

pub fn record_deque_window(times: &mut VecDeque<u64>, now_us: u64, window_us: u64) -> u64 {
    while let Some(&ts) = times.front() {
        if now_us.saturating_sub(ts) > window_us {
            let _ = times.pop_front();
        } else {
            break;
        }
    }
    times.push_back(now_us);
    times.len() as u64
}

pub fn record_window(times: &mut Vec<u64>, now: u64, window: u64) -> usize {
    times.retain(|&t| now.saturating_sub(t) < window);
    times.push(now);
    times.len()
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

pub(crate) fn invoke_service_fn(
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
pub(crate) struct ServiceTime {
    pub now: i64,
    pub elapsed: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct ServiceTimerState {
    pub interval: u64,
    pub next: u64,
    pub waiting: bool,
}

pub(crate) struct ServiceMessage {
    pub arrival: i64,
    pub handler: u32,
    pub timer: bool,
    pub arguments: Vec<Value>,
}

pub(crate) struct ServiceCallResult {
    pub function: u32,
    pub result_type: u32,
    pub status: ServiceStatus,
    pub returned: bool,
    pub updated: bool,
    pub value: Option<Value>,
    pub new_state: Option<Value>,
    pub defect: Option<Defect>,
}

pub(crate) struct FailureInfo {
    pub status: ServiceStatus,
    pub now: i64,
    pub function: u32,
    pub defect: Option<Box<Defect>>,
}

pub(crate) struct StepReply {
    pub timer: bool,
    pub handler: u32,
    pub updated: bool,
    pub status: ServiceStatus,
    pub result_type: u32,
    pub value: Option<Value>,
    pub defect: Option<Defect>,
}

pub fn encoded_copy(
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

pub fn extract_replacement(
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
pub(crate) fn call_handler(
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

pub(crate) fn advance_timer_state(timer: &mut ServiceTimerState, elapsed: u64) {
    timer.next = advance_timer_due(timer.next, timer.interval, elapsed);
}

pub(crate) struct ActorMachine {
    pub descriptor: u32,
    pub image_key: u64,
    pub heap: Heap,
    pub state: Value,
    pub timers: Vec<ServiceTimerState>,
    pub mailbox: VecDeque<ServiceMessage>,
    pub running: bool,
    pub sequence: u64,
    pub snapshot_sequence: u64,
    pub current_encoding: Vec<u8>,
    pub failures: Vec<u64>,
    pub restarts: Vec<u64>,
    pub last_clock: u64,
}

impl ActorMachine {
    pub(crate) fn open<S: ActorStore>(
        prog: &ProgramView<'_>,
        descriptor: u32,
        store: &mut S,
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

        for rec in store.load_records() {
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
                let Some(parsed) = read_log_record(&rec.bytes) else {
                    return Err(FailureInfo {
                        status: ServiceStatus::SavedInvalid,
                        now: time.now,
                        function: NO_INDEX,
                        defect: None,
                    });
                };
                let hdr = parsed.header;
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
                if parsed.arguments.len() != expected_arg_types.len() {
                    return Err(FailureInfo {
                        status: ServiceStatus::SavedInvalid,
                        now: time.now,
                        function: NO_INDEX,
                        defect: None,
                    });
                }
                let mut decoded_args = Vec::with_capacity(expected_arg_types.len());
                for (&arg_ty, raw_arg) in expected_arg_types.iter().zip(&parsed.arguments) {
                    let Ok(v) = decode_value(&heap, &prog.file.types, arg_ty, raw_arg) else {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    };
                    decoded_args.push(v);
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
                if state_checksum(&encoded) != hdr.state_checksum {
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
        };

        if snapshot_due {
            let bytes = if !initial_encoded.is_empty() {
                initial_encoded.clone()
            } else {
                current_encoding.clone()
            };
            if !store.save_snapshot(sequence, ikey, bytes) {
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

    pub(crate) fn poll_timers(&mut self, time: ServiceTime) {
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

    pub(crate) fn start_timers(&mut self, time: ServiceTime) {
        for t in &mut self.timers {
            t.waiting = false;
            t.next = time.elapsed;
        }
        self.poll_timers(time);
    }

    pub(crate) fn deadlines(&self, until: u64) -> (u64, u64) {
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

    pub(crate) fn enqueue(
        &mut self,
        file: &BytecodeFile,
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
            if handler.read_only {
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

    fn persist<S: ActorStore>(
        &mut self,
        file: &BytecodeFile,
        store: &mut S,
        msg: &ServiceMessage,
        encoded_state: &[u8],
    ) -> bool {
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
            state_checksum: state_checksum(encoded_state),
        };
        let mut encoded_args: Vec<Vec<u8>> = Vec::with_capacity(count as usize);
        for i in 0..count as usize {
            let mut arg_buf = Vec::new();
            let arg_ty = file.services[self.descriptor as usize].tools[msg.handler as usize]
                .argument_types[i];
            if encode_value(&file.types, arg_ty, &msg.arguments[i], &mut arg_buf).is_err() {
                return false;
            }
            encoded_args.push(arg_buf);
        }
        let arg_slices: Vec<&[u8]> = encoded_args.iter().map(Vec::as_slice).collect();
        let Some(bytes) = write_log_record(&header, &arg_slices) else {
            return false;
        };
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

    pub(crate) fn step<S: ActorStore>(
        &mut self,
        prog: &ProgramView<'_>,
        store: &mut S,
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
            Some(&mut encoded),
        );

        let mut status = call.status;
        let mut updated = call.updated;
        let mut event_failure: Option<FailureInfo> = None;

        if call.returned && status == ServiceStatus::Ok && updated {
            if !self.persist(prog.file, store, &msg, &encoded) {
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
                if let Some(next_state) = call.new_state {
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
