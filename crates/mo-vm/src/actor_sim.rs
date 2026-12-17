use std::cell::{Cell, RefCell};
use std::rc::Rc;

use mo_bytecode::{BytecodeFile, Capability, NO_INDEX};
use mo_def::SimOpId;
use mo_def::limits::{
    MO_LIMIT_SAVED_BYTES, MO_LIMIT_SIMULATION_TICKS, MO_LIMIT_STORES, MO_TIME_MAX_US,
};
use mo_heap::print::value_print;
use mo_heap::saved::{copy_saved, encode_value};
use mo_heap::{Heap, Value};

use crate::actor_bridge::{SimHandle, call_remote_actor, make_sim_send_error};
use crate::actor_core::{
    ActorMachine, ActorStore, FailureInfo, LOG_RECORD_HEADER_BYTES, ProgramView, ServiceStatus,
    ServiceTime, StepReply, StoreRecord, StoreRecordKind,
};
use crate::{Defect, Image};

thread_local! {
    static OPEN_STORES: Cell<u32> = const { Cell::new(0) };
}

pub(crate) struct SimStore {
    snapshot: Option<StoreRecord>,
    log: Vec<StoreRecord>,
    head: Option<u64>,
}

impl SimStore {
    pub(crate) fn open() -> Result<Self, ()> {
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
}

impl ActorStore for SimStore {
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

pub(crate) struct SimulationInner {
    descriptor: u32,
    store: SimStore,
    machine: Option<ActorMachine>,
    time: ServiceTime,
}

impl SimulationInner {
    fn is_running(&self) -> bool {
        self.machine.as_ref().is_some_and(|l| l.running)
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
                let Some(ref mut lp) = self.machine else {
                    break;
                };
                lp.step(prog, &mut self.store, self.time)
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
        self.machine = None;
        match ActorMachine::open(prog, self.descriptor, &mut self.store, self.time) {
            Ok(lp) => {
                self.machine = Some(lp);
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
    machine: Option<ActorMachine>,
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
            machine: None,
            time: ServiceTime { now, elapsed: 0 },
            restarts: 0,
        })
    }

    #[must_use]
    pub fn running(&self) -> bool {
        self.machine.as_ref().is_some_and(|l| l.running)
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
        let Some(ref lp) = self.machine else {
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
        self.machine = None;
        let prog = ProgramView::from_image(self.image);
        match ActorMachine::open(&prog, self.descriptor, &mut self.store, self.time) {
            Ok(lp) => {
                self.machine = Some(lp);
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
                let Some(ref mut lp) = self.machine else {
                    break;
                };
                lp.step(&prog, &mut self.store, self.time)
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
        if self.machine.is_none() {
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
            let Some(ref lp) = self.machine else {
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
            let Some(ref mut lp) = self.machine else {
                return (SimulationSent::Down, out);
            };
            lp.enqueue(file, tool, &copied, self.time)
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
            self.machine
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
                let (due, next) = match self.machine.as_ref() {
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
        self.machine = None;
    }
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
            machine: None,
            time: ServiceTime {
                now: start_time,
                elapsed: 0,
            },
        };
        inner.open_and_drain(prog, SimOpId::Start)?;
        let handle = SimHandle::Simulation(Box::new(RefCell::new(inner)));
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
                        let Some(lp) = sim.machine.as_ref() else {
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
                    let Some(lp) = sim.machine.as_mut() else {
                        return make_sim_send_error(
                            caller_heap,
                            file,
                            result_type,
                            true,
                            "Simulation.send: allocation failed while returning ServiceDown; nothing was queued or committed".to_string(),
                        );
                    };
                    let enq_status = lp.enqueue(file, tool, &copied, sim_time);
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
                            .machine
                            .as_ref()
                            .map_or((0, 0), |lp| lp.deadlines(until));
                        if firings > MO_LIMIT_SIMULATION_TICKS {
                            return Err(format!(
                                "Simulation.advance: {firings} firings exceed MO_LIMIT_SIMULATION_TICKS ({MO_LIMIT_SIMULATION_TICKS}); no handler ran, the clock did not move and nothing was committed"
                            ));
                        }
                        loop {
                            let (count, next) = sim
                                .machine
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
                    sim.machine = None;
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
    use crate::Limits;
    use crate::actor_bridge::{ActorCallReply, decode_mutating_reply};
    use mo_bytecode::types::TypeTable;
    use mo_bytecode::{
        AnchorExpectation, BYTECODE_FLAGS_SERVICES, BYTECODE_MAGIC, BYTECODE_MAJOR, BYTECODE_MINOR,
        ConstantDef, ConstantValue, DebugEntry, FunctionDef, FunctionKind, Header, LayoutDef,
        LayoutKind, ModuleDef, OPCODE_VARIABLE_SHIFT, ParamOwnership, ParameterDef, ServiceDef,
        ServiceTimer, ServiceTool, TypeCase, TypeDef, TypeField, TypeKind,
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
                "_MO_DURABLE_ACTOR".into(),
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
    fn remote_actor_error_paths_and_mutating_reply_decoding() {
        let image = make_service_image();
        let heap = Heap::new(1024 * 1024);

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
