mod http;
mod invariants;
mod mailbox;
mod multicore;
mod ops;
mod sim;
mod types;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use mo_bytecode::{BytecodeFile, Capability};
use mo_def::HostOpId;
use mo_def::limits::{
    MO_LIMIT_PROCESS_EXIT_HISTORY, MO_LIMIT_PROCESS_REDUCTIONS, MO_LIMIT_PROCESS_SIM_STEPS,
};
use mo_heap::{Heap, HeapObj, Value};
use mo_host::trace::{TRACE_WAKE_STEP, TRACE_WAKE_TIMER};
use mo_host::{
    HostContext, clock_advance_fake, clock_advance_fake_to, clock_fake_now, clock_sleep_validate,
    finish_blocking_io,
};

use crate::code_server::{CodeGeneration, CodeServer};
use crate::rewind::{self, RewindRun, StepSnapshot};
use crate::upgrade_bridge::{CodeUpgradeReceiver, DrainOutcome, UpgradeCommand};
use crate::{
    CallObserver, ControlledOutcome, ExecCtx, Globals, Image, Limits, Outcome, RegState, VmStack,
};

pub use sim::{SimConfig, SimFaultEvent, SimReport, SimTraceEvent};
pub use types::make_simulated_processes_capability;
pub(crate) use types::{
    BlockingIoSuspend, ClockSleepRequest, ProcessOpRequest, ProcessesCap, StepOutcome,
    is_process_host_op, make_real_processes_capability,
};

#[cfg(test)]
use sim::{RealEvent, SchedulerDriver, SimDriver};
#[cfg(test)]
use types::{
    ChildBudget, ExitReason, MailboxEntry, MailboxSlot, MonitorEntry, ProcHeap, ProcState,
    ProcessVm, SignalKind,
};

#[cfg(not(test))]
use sim::{RealEvent, SchedulerDriver, SimDriver};
#[cfg(not(test))]
use types::{
    ExitReason, IoCompletion, MailboxSlot, MonitorEntry, ProcHeap, ProcState, ProcessVm,
    RECV_ERR_TIMED_OUT, RewindCapture, RewindTarget, SEND_ERR_FULL, SIM_JITTER_MIN_REDUCTIONS,
    SIM_JITTER_SPAN_REDUCTIONS, SIM_PREEMPT_TICK_US, SignalKind, TimerEvent, WaitState,
};
#[cfg(test)]
use types::{
    IoCompletion, RECV_ERR_TIMED_OUT, RewindCapture, RewindTarget, SEND_ERR_FULL,
    SIM_JITTER_MIN_REDUCTIONS, SIM_JITTER_SPAN_REDUCTIONS, SIM_PREEMPT_TICK_US, TimerEvent,
    WaitState,
};

static NEXT_SCHEDULER_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn image_uses_processes(file: &BytecodeFile) -> bool {
    file.types.items.iter().any(|t| {
        matches!(
            t.capability,
            Some(
                Capability::Processes
                    | Capability::Pid
                    | Capability::Mailbox
                    | Capability::MonitorRef
                    | Capability::ProcessId
                    | Capability::HttpServer
                    | Capability::HttpListener
            )
        )
    })
}

pub(super) struct PendingDrain {
    pub(super) deadline: Instant,
    pub(super) force_purge: bool,
    pub(super) reply: SyncSender<Result<DrainOutcome, Vec<u64>>>,
}

pub(crate) struct Scheduler<'a, 'k, 'f> {
    pub(crate) scheduler_id: u64,
    pub(crate) code_server: CodeServer<'a>,
    pub(crate) old_process_count: usize,
    pub(crate) upgrade_rx: Option<CodeUpgradeReceiver>,
    pub(crate) pending_drain: Option<PendingDrain>,
    pub(crate) host: &'a mut HostContext,
    pub(crate) root_limits: Limits,
    pub(crate) root_hash_key: [u64; 2],
    pub(crate) work_remaining: Option<u64>,
    pub(crate) keep_running: Option<&'k mut (dyn FnMut() -> bool + 'f)>,
    pub(crate) observer: Option<&'a mut CallObserver>,
    pub(crate) total_steps: u64,
    pub(crate) driver: SchedulerDriver,
    pub(crate) forced_sim: bool,
    pub(crate) trace_scheduling: bool,
    pub(crate) bound_caps: Vec<Arc<ProcessesCap>>,
    pub(crate) procs: HashMap<u64, ProcessVm<'a>>,
    pub(crate) live_children: usize,
    pub(crate) ready_queue: VecDeque<u64>,
    pub(crate) mailboxes: HashMap<u64, MailboxSlot>,
    pub(crate) dropped_mailboxes: Rc<RefCell<Vec<u64>>>,
    pub(crate) monitors: HashMap<u64, MonitorEntry>,
    pub(crate) timers: BTreeMap<(u64, u64), TimerEvent>,
    pub(crate) timer_deadlines: HashMap<u64, u64>,
    pub(crate) fake_http_waiters: Vec<u64>,
    pub(crate) last_exit_reasons: HashMap<u64, ExitReason>,
    pub(crate) exit_history_order: VecDeque<u64>,
    pub(crate) next_pid: u64,
    pub(crate) next_mailbox_id: u64,
    pub(crate) next_monitor_id: u64,
    pub(crate) next_timer_id: u64,
    pub(crate) next_waiter_id: u64,
    pub(crate) next_io_id: u64,
    pub(crate) root_outcome: Option<ControlledOutcome>,
    pub(crate) rewind_target: Option<RewindTarget>,
    pub(crate) rewind_captured: Option<RewindCapture>,
    pub(crate) scheduler_workers: usize,
}

pub(crate) struct RunRootRequest<'a, 'k, 'f> {
    pub(crate) image: &'a Image,
    pub(crate) root_heap: &'a Heap,
    pub(crate) host: &'a mut HostContext,
    pub(crate) limits: Limits,
    pub(crate) stack: VmStack,
    pub(crate) stack_bytes: usize,
    pub(crate) work_remaining: Option<u64>,
    pub(crate) keep_running: Option<&'k mut (dyn FnMut() -> bool + 'f)>,
    pub(crate) observer: Option<&'a mut CallObserver>,
    pub(crate) sim_config: Option<SimConfig>,
    pub(crate) scheduler_workers: usize,
}

pub(crate) struct RunRootUpgradableRequest<'a, 'k, 'f> {
    pub(crate) code_server: CodeServer<'static>,
    pub(crate) root_heap: Heap,
    pub(crate) host: &'a mut HostContext,
    pub(crate) limits: Limits,
    pub(crate) stack: VmStack,
    pub(crate) stack_bytes: usize,
    pub(crate) keep_running: Option<&'k mut (dyn FnMut() -> bool + 'f)>,
    pub(crate) upgrade_rx: CodeUpgradeReceiver,
    pub(crate) scheduler_workers: usize,
}

pub(crate) fn run_root_upgradable(
    req: RunRootUpgradableRequest<'_, '_, '_>,
) -> (ControlledOutcome, u64) {
    let mut sched = Scheduler::new_upgradable(req);
    sched.scan_initial_caps();
    let outcome = sched.run_loop();
    if matches!(outcome, ControlledOutcome::Returned(_))
        && sched
            .host
            .http_drain_flag()
            .is_some_and(|d| d.load(Ordering::Acquire))
    {
        sched.drain_children(Duration::from_secs(5));
    }
    if let Some(rx) = sched.upgrade_rx.take() {
        rx.wake.clear_waker();
    }
    sched.shutdown_children();
    sched.reset_bound_caps();
    (outcome, sched.total_steps)
}

pub(crate) fn run_root(
    req: RunRootRequest<'_, '_, '_>,
) -> (ControlledOutcome, u64, Option<SimReport>) {
    let mut sched = Scheduler::new(req, None);
    sched.scan_initial_caps();
    let outcome = sched.run_loop();
    if matches!(outcome, ControlledOutcome::Returned(_))
        && sched
            .host
            .http_drain_flag()
            .is_some_and(|d| d.load(Ordering::Acquire))
    {
        sched.drain_children(Duration::from_secs(5));
    }
    sched.shutdown_children();
    sched.reset_bound_caps();
    let total_steps = sched.total_steps;
    let report = match sched.driver {
        SchedulerDriver::Simulated(sim) if sim.config.record_trace => Some(sim.into_report()),
        _ => None,
    };
    (outcome, total_steps, report)
}

pub(crate) struct RunRewindRequest<'a> {
    pub(crate) image: &'a Image,
    pub(crate) root_heap: &'a Heap,
    pub(crate) host: &'a mut HostContext,
    pub(crate) limits: Limits,
    pub(crate) fn_idx: u32,
    pub(crate) stack: VmStack,
    pub(crate) stack_bytes: usize,
    pub(crate) target_step: u64,
    pub(crate) limit: u64,
    pub(crate) inspect: Option<(&'a str, Option<&'a str>)>,
}

pub(crate) fn run_rewind(rreq: RunRewindRequest<'_>) -> RewindRun {
    let RunRewindRequest {
        image,
        root_heap,
        host,
        limits,
        fn_idx,
        stack,
        stack_bytes,
        target_step,
        limit,
        inspect,
    } = rreq;
    let req = RunRootRequest {
        image,
        root_heap,
        host,
        limits,
        stack,
        stack_bytes,
        work_remaining: Some(limit),
        keep_running: None,
        observer: None,
        sim_config: None,
        scheduler_workers: 1,
    };
    let target = RewindTarget {
        step: target_step,
        inspect: inspect.map(|(n, p)| (n.to_string(), p.map(str::to_string))),
    };
    let mut sched = Scheduler::new(req, Some(target));
    sched.scan_initial_caps();
    let controlled = sched.run_loop();
    let step = sched.total_steps;
    let cursor = sched
        .host
        .trace_player()
        .map_or(0, |player| player.events_consumed());
    let captured = sched.rewind_captured.take();
    sched.shutdown_children();
    sched.reset_bound_caps();

    if let Some(mut cap) = captured {
        cap.snapshot.host_events_consumed = cursor;
        return RewindRun {
            outcome: Outcome::Returned(Value::Unit),
            step,
            snapshot: Some(cap.snapshot),
            inspected: cap.inspected,
            value: cap.value,
            checkpoint: None,
        };
    }

    let outcome = match controlled {
        ControlledOutcome::Returned(v) => Outcome::Returned(v),
        ControlledOutcome::Failed(d) => Outcome::Failed(d),
        ControlledOutcome::Stopped(d) => Outcome::Stopped(d),
        ControlledOutcome::Cancelled => Outcome::Stopped(sched.build_proc_defect(
            0,
            "internal error: instruction budget exhausted".to_string(),
            None,
            0,
            None,
        )),
    };
    let mut snapshot = match &outcome {
        Outcome::Failed(defect) => rewind::snapshot_from_defect(
            &image.file,
            step,
            defect,
            format!("failed: {}", defect.reason),
        ),
        Outcome::Stopped(defect) => rewind::snapshot_from_defect(
            &image.file,
            step,
            defect,
            format!("stopped: {}", defect.reason),
        ),
        Outcome::Returned(_) => StepSnapshot {
            step,
            function_idx: fn_idx,
            function_name: image.file.function_name(fn_idx).to_string(),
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
        inspected: None,
        value: None,
        checkpoint: None,
    }
}

impl<'a, 'k, 'f> Scheduler<'a, 'k, 'f> {
    fn new(req: RunRootRequest<'a, 'k, 'f>, rewind_target: Option<RewindTarget>) -> Self {
        let RunRootRequest {
            image,
            root_heap,
            host,
            limits,
            stack,
            stack_bytes,
            work_remaining,
            keep_running,
            observer,
            sim_config,
            scheduler_workers,
        } = req;
        let code_server = CodeServer::single(image);
        let init_gen = code_server.current_id();
        let scheduler_id = NEXT_SCHEDULER_ID.fetch_add(1, Ordering::Relaxed);
        let root_hash_key = root_heap.hash_key();
        let mut procs = HashMap::new();
        procs.insert(
            0,
            ProcessVm {
                generation: init_gen,
                code_swap_pending: false,
                heap: ProcHeap::Borrowed(root_heap),
                limits,
                stack,
                stack_bytes,
                state: ProcState::Runnable,
                owned_mailboxes: Vec::new(),
                trap_exits_mailboxes: Vec::new(),
                links: BTreeSet::new(),
                outgoing_monitors: BTreeSet::new(),
                incoming_monitors: BTreeSet::new(),
                stop_waiters: Vec::new(),
                budget: None,
            },
        );
        let mut ready_queue = VecDeque::new();
        ready_queue.push_back(0);
        let forced_sim = sim_config.is_some();
        let driver = match sim_config {
            Some(cfg) => SchedulerDriver::Simulated(SimDriver::with_config(cfg)),
            None => SchedulerDriver::new_real(),
        };
        Self {
            scheduler_id,
            code_server,
            old_process_count: 0,
            upgrade_rx: None,
            pending_drain: None,
            host,
            root_limits: limits,
            root_hash_key,
            work_remaining,
            keep_running,
            observer,
            total_steps: 0,
            driver,
            forced_sim,
            trace_scheduling: false,
            bound_caps: Vec::new(),
            procs,
            live_children: 0,
            ready_queue,
            mailboxes: HashMap::new(),
            dropped_mailboxes: Rc::new(RefCell::new(Vec::new())),
            monitors: HashMap::new(),
            timers: BTreeMap::new(),
            timer_deadlines: HashMap::new(),
            fake_http_waiters: Vec::new(),
            last_exit_reasons: HashMap::new(),
            exit_history_order: VecDeque::new(),
            next_pid: 1,
            next_mailbox_id: 1,
            next_monitor_id: 1,
            next_timer_id: 1,
            next_waiter_id: 1,
            next_io_id: 1,
            root_outcome: None,
            rewind_target,
            rewind_captured: None,
            scheduler_workers: scheduler_workers.max(1),
        }
    }

    fn new_upgradable(req: RunRootUpgradableRequest<'a, 'k, 'f>) -> Self {
        let RunRootUpgradableRequest {
            code_server,
            root_heap,
            host,
            limits,
            stack,
            stack_bytes,
            keep_running,
            upgrade_rx,
            scheduler_workers,
        } = req;
        let init_gen = code_server.current_id();
        let scheduler_id = NEXT_SCHEDULER_ID.fetch_add(1, Ordering::Relaxed);
        let root_hash_key = root_heap.hash_key();
        let mut procs = HashMap::new();
        procs.insert(
            0,
            ProcessVm {
                generation: init_gen,
                code_swap_pending: false,
                heap: ProcHeap::Owned(root_heap),
                limits,
                stack,
                stack_bytes,
                state: ProcState::Runnable,
                owned_mailboxes: Vec::new(),
                trap_exits_mailboxes: Vec::new(),
                links: BTreeSet::new(),
                outgoing_monitors: BTreeSet::new(),
                incoming_monitors: BTreeSet::new(),
                stop_waiters: Vec::new(),
                budget: None,
            },
        );
        let mut ready_queue = VecDeque::new();
        ready_queue.push_back(0);
        let mut driver = SchedulerDriver::new_real();
        if let Some(tx) = driver.ensure_real_channel() {
            upgrade_rx.wake.set_waker(move || {
                let _ = tx.send(RealEvent::UpgradeWake);
            });
        }
        Self {
            scheduler_id,
            code_server,
            old_process_count: 0,
            upgrade_rx: Some(upgrade_rx),
            pending_drain: None,
            host,
            root_limits: limits,
            root_hash_key,
            work_remaining: None,
            keep_running,
            observer: None,
            total_steps: 0,
            driver,
            forced_sim: false,
            trace_scheduling: false,
            bound_caps: Vec::new(),
            procs,
            live_children: 0,
            ready_queue,
            mailboxes: HashMap::new(),
            dropped_mailboxes: Rc::new(RefCell::new(Vec::new())),
            monitors: HashMap::new(),
            timers: BTreeMap::new(),
            timer_deadlines: HashMap::new(),
            fake_http_waiters: Vec::new(),
            last_exit_reasons: HashMap::new(),
            exit_history_order: VecDeque::new(),
            next_pid: 1,
            next_mailbox_id: 1,
            next_monitor_id: 1,
            next_timer_id: 1,
            next_waiter_id: 1,
            next_io_id: 1,
            root_outcome: None,
            rewind_target: None,
            rewind_captured: None,
            scheduler_workers: scheduler_workers.max(1),
        }
    }

    pub(super) fn image_for_gen(&self, gen_id: u64) -> &Image {
        self.code_server
            .get(gen_id)
            .unwrap_or_else(|| self.code_server.current())
            .image()
    }

    pub(super) fn file_for_gen(&self, gen_id: u64) -> &BytecodeFile {
        self.image_for_gen(gen_id).file()
    }

    pub(super) fn file_for_proc(&self, pid: u64) -> &BytecodeFile {
        let gen_id = self
            .procs
            .get(&pid)
            .map_or_else(|| self.code_server.current_id(), |p| p.generation);
        self.file_for_gen(gen_id)
    }

    pub(super) fn release_old_process_slot(&mut self) {
        self.old_process_count = self.old_process_count.saturating_sub(1);
        if self.old_process_count == 0 {
            self.code_server.reclaim_old();
            if let Some(drain) = self.pending_drain.take() {
                let _ = drain.reply.send(Ok(DrainOutcome::Drained));
            }
        }
    }

    fn pinned_old_pids(&self) -> Vec<u64> {
        let cur = self.code_server.current_id();
        let mut pids: Vec<u64> = self
            .procs
            .iter()
            .filter(|(_, p)| p.generation != cur)
            .map(|(&pid, _)| pid)
            .collect();
        pids.sort_unstable();
        pids
    }

    fn image_uses_single_core_only_ops(&self) -> bool {
        use mo_bytecode::{OPCODE_MASK, OPCODE_VARIABLE_SHIFT};
        use mo_def::Opcode;
        for func in &self.code_server.current().file().functions {
            let code = &func.code;
            let mut pc = 0usize;
            while pc < code.len() {
                let head = code[pc];
                let Some(info) = Opcode::find(head & OPCODE_MASK) else {
                    break;
                };
                let fixed = usize::from(info.fixed_count);
                let variable = usize::from((head >> OPCODE_VARIABLE_SHIFT) as u16);
                if info.opcode == Opcode::Host
                    && pc + 2 < code.len()
                    && let Some(op) = HostOpId::from_u32(code[pc + 2])
                    && matches!(
                        op,
                        HostOpId::ProcessesSimulated
                            | HostOpId::HttpServerFake
                            | HostOpId::HttpServerFakeOpen
                            | HostOpId::HttpServerFakeWs
                    )
                {
                    return true;
                }
                pc += 1 + fixed + variable;
            }
        }
        false
    }

    fn should_upgrade_to_multicore(&self, req: &ProcessOpRequest) -> bool {
        if self.scheduler_workers <= 1
            || self.driver.is_simulated()
            || self.forced_sim
            || self.rewind_target.is_some()
            || self.observer.is_some()
            || self.code_server.current().image().trace.is_some()
            || self.host.trace_recorder().is_some()
            || self.host.trace_player().is_some()
            || self.host.chaos().is_some()
            || self.work_remaining.is_some_and(|w| w != u64::MAX)
            || self.live_children != 0
            || !self.timers.is_empty()
            || self.driver.in_flight_io() != 0
            || !self.fake_http_waiters.is_empty()
            || self.pending_drain.is_some()
            || self.image_uses_single_core_only_ops()
        {
            return false;
        }
        let is_real_cap = |val: &Value| {
            val.as_capability()
                .inner
                .downcast_ref::<Arc<ProcessesCap>>()
                .is_some_and(|c| c.simulated_seed.is_none())
        };
        match req.op {
            HostOpId::ProcessesSpawn | HostOpId::ProcessesSpawnLinked => is_real_cap(&req.args[0]),
            HostOpId::HttpListenerAcceptSpawn => {
                !mo_host::http_server::is_fake_listener(&req.args[0]) && is_real_cap(&req.args[1])
            }
            _ => false,
        }
    }

    fn scan_initial_caps(&mut self) {
        let vals: Vec<Value> = self
            .procs
            .get(&0)
            .map(|p| p.stack.regs.clone())
            .unwrap_or_default();
        for val in &vals {
            let Value::Ref(r) = val else {
                continue;
            };
            let HeapObj::Capability(cap) = r.obj() else {
                continue;
            };
            match cap.kind {
                Capability::Clock => {
                    self.host.register_fake_clock(val);
                }
                Capability::Processes => {
                    let _ = self.bind_processes_cap(val);
                }
                _ => {}
            }
        }
    }

    fn reset_bound_caps(&mut self) {
        for cap in self.bound_caps.drain(..) {
            let _ = cap.scheduler_id.compare_exchange(
                self.scheduler_id,
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    fn advance_sim_time_to(&mut self, target_us: u64) {
        let delta = if let SchedulerDriver::Simulated(sim) = &mut self.driver {
            if target_us > sim.virtual_now_us {
                let d = target_us - sim.virtual_now_us;
                sim.virtual_now_us = target_us;
                d
            } else {
                0
            }
        } else {
            0
        };
        if delta > 0 {
            self.host.advance_fake_clocks(delta);
        }
    }

    fn advance_sim_time_by(&mut self, delta_us: u64) {
        if delta_us == 0 {
            return;
        }
        let applied = if let SchedulerDriver::Simulated(sim) = &mut self.driver {
            let prev = sim.virtual_now_us;
            sim.virtual_now_us = sim.virtual_now_us.saturating_add(delta_us);
            sim.virtual_now_us - prev
        } else {
            0
        };
        if applied > 0 {
            self.host.advance_fake_clocks(applied);
        }
    }

    fn check_sim_step_budget(&mut self) -> bool {
        let ok = match &mut self.driver {
            SchedulerDriver::Simulated(sim) => sim.step_budget(),
            SchedulerDriver::Real { .. } => true,
        };
        if !ok {
            let defect = self.build_proc_defect(
                0,
                "simulated process scheduler exceeded step limit".to_string(),
                None,
                MO_LIMIT_PROCESS_SIM_STEPS as usize,
                None,
            );
            self.root_outcome = Some(ControlledOutcome::Stopped(defect));
        }
        ok
    }
}

impl Scheduler<'_, '_, '_> {
    fn run_loop(&mut self) -> ControlledOutcome {
        loop {
            if self.rewind_captured.is_some() {
                return ControlledOutcome::Cancelled;
            }
            if let Some(outcome) = self.root_outcome.take() {
                return outcome;
            }
            self.drain_dropped_mailboxes();

            if self.trace_scheduling
                && let Some(player) = self.host.trace_player()
            {
                if !self.replay_step(&player) {
                    continue;
                }
                if self.rewind_captured.is_some() {
                    return ControlledOutcome::Cancelled;
                }
                if let Some(outcome) = self.root_outcome.take() {
                    return outcome;
                }
                continue;
            }

            self.poll_upgrade_commands();
            self.check_pending_drain();
            self.drain_io_completions();
            self.poll_fake_http_waiters();
            self.fire_due_timers();
            if let Some(outcome) = self.root_outcome.take() {
                return outcome;
            }

            if let Some(pid) = self.pop_next_ready() {
                if !self.procs.contains_key(&pid) {
                    continue;
                }
                if !self.check_sim_step_budget() {
                    continue;
                }
                if self.trace_scheduling
                    && let Some(recorder) = self.host.trace_recorder()
                {
                    recorder.record_process_wake(TRACE_WAKE_STEP, pid);
                }
                self.run_process_slice(pid);
                self.drain_dropped_mailboxes();
                self.poll_fake_http_waiters();
                self.maybe_verify_invariants();
                continue;
            }

            if !self.procs.contains_key(&0) {
                return self
                    .root_outcome
                    .take()
                    .unwrap_or(ControlledOutcome::Returned(Value::Unit));
            }

            if self.check_cancelled() {
                return ControlledOutcome::Cancelled;
            }

            if self.driver.is_simulated() {
                if let Some((&(deadline, _), _)) = self.timers.iter().next() {
                    if !self.check_sim_step_budget() {
                        continue;
                    }
                    self.advance_sim_time_to(deadline);
                    self.fire_due_timers();
                    continue;
                }
                return self.root_deadlock_defect();
            }

            if self.timers.is_empty()
                && self.driver.in_flight_io() == 0
                && self.pending_drain.is_none()
            {
                return self.root_deadlock_defect();
            }
            self.wait_real_event();
        }
    }

    fn poll_upgrade_commands(&mut self) {
        let mut cmds = Vec::new();
        if let Some(ref rx) = self.upgrade_rx {
            while let Ok(cmd) = rx.rx.try_recv() {
                cmds.push(cmd);
            }
        }
        for cmd in cmds {
            match cmd {
                UpgradeCommand::DrainOld {
                    timeout_ms,
                    force_purge,
                    reply,
                } => {
                    if !self.code_server.has_old() {
                        let _ = reply.send(Ok(DrainOutcome::Drained));
                    } else if self.pending_drain.is_some() {
                        let _ = reply.send(Err(self.pinned_old_pids()));
                    } else {
                        self.pending_drain = Some(PendingDrain {
                            deadline: Instant::now() + Duration::from_millis(timeout_ms),
                            force_purge,
                            reply,
                        });
                        self.check_pending_drain();
                    }
                }
                UpgradeCommand::Activate {
                    wire,
                    main_fn,
                    actors_by_name,
                    external_actors,
                    reply,
                } => {
                    if self.code_server.has_old() {
                        let _ = reply.send(Err(
                            "old generation is still active; drain before activating".to_string(),
                        ));
                        continue;
                    }
                    let file = match mo_bytecode::load(&wire) {
                        Ok(f) => f,
                        Err(e) => {
                            let _ = reply.send(Err(format!("invalid upgrade bytecode: {e}")));
                            continue;
                        }
                    };
                    let image = match Image::init(file, self.root_limits) {
                        Ok(img) => img,
                        Err(e) => {
                            let _ = reply.send(Err(format!(
                                "failed to initialize upgrade image: {}",
                                e.1.reason
                            )));
                            continue;
                        }
                    };
                    let new_gen_id = self.code_server.current_id() + 1;
                    let new_gen = CodeGeneration::owned(
                        new_gen_id,
                        image,
                        Some(main_fn),
                        actors_by_name,
                        external_actors,
                    );
                    self.code_server.promote(new_gen);
                    self.old_process_count = self.procs.len();
                    let mut mboxes_to_signal = Vec::new();
                    for proc in self.procs.values_mut() {
                        proc.code_swap_pending = true;
                        mboxes_to_signal.extend_from_slice(&proc.owned_mailboxes);
                    }
                    let mut overflow_pids = Vec::new();
                    for mbox_id in mboxes_to_signal {
                        if let Err(victim) =
                            self.try_enqueue_signal(mbox_id, SignalKind::CodeSwap)
                        {
                            overflow_pids.push(victim);
                        }
                    }
                    for victim in overflow_pids {
                        if victim == 0 {
                            if self.root_outcome.is_none() {
                                let defect = self.build_proc_defect(
                                    0,
                                    "mailbox signal queue limit exceeded".to_string(),
                                    None,
                                    mo_def::limits::MO_LIMIT_PROCESS_MAILBOX_SIGNALS as usize,
                                    None,
                                );
                                self.root_outcome = Some(ControlledOutcome::Stopped(defect));
                            }
                        } else if self.procs.contains_key(&victim) {
                            self.terminate_process(victim, ExitReason::OutOfMemory);
                        }
                    }
                    if self.old_process_count == 0 {
                        self.code_server.reclaim_old();
                    }
                    let _ = reply.send(Ok(new_gen_id));
                }
            }
        }
    }

    fn check_pending_drain(&mut self) {
        let Some(ref drain) = self.pending_drain else {
            return;
        };
        if self.old_process_count == 0 || !self.code_server.has_old() {
            self.code_server.reclaim_old();
            if let Some(drain) = self.pending_drain.take() {
                let _ = drain.reply.send(Ok(DrainOutcome::Drained));
            }
            return;
        }
        if Instant::now() < drain.deadline {
            return;
        }
        let Some(drain) = self.pending_drain.take() else {
            return;
        };
        let pinned = self.pinned_old_pids();
        if !drain.force_purge {
            let _ = drain.reply.send(Err(pinned));
            return;
        }
        let count = pinned.len();
        for pid in pinned {
            if pid != 0 && self.procs.contains_key(&pid) {
                self.terminate_process(pid, ExitReason::CodePurged);
            }
        }
        let cur_id = self.code_server.current_id();
        if self.procs.get(&0).is_some_and(|p| p.generation != cur_id) {
            let _ = self.reenter_main_in_current();
        }
        if self.old_process_count == 0 {
            self.code_server.reclaim_old();
        }
        let _ = drain.reply.send(Ok(DrainOutcome::Purged { count }));
    }

    fn reenter_main_in_current(&mut self) -> Result<(), String> {
        let cur_id = self.code_server.current_id();
        let (prev_links, prev_incoming_monitors, prev_stop_waiters, old_gen) =
            if let Some(mut dead) = self.procs.remove(&0) {
                self.cancel_proc_wait(0, &mut dead.state);
                for mbox_id in std::mem::take(&mut dead.owned_mailboxes) {
                    self.close_mailbox(mbox_id);
                }
                for mon_id in std::mem::take(&mut dead.outgoing_monitors) {
                    if let Some(entry) = self.monitors.remove(&mon_id) {
                        if let Some(target) = self.procs.get_mut(&entry.target_pid) {
                            target.incoming_monitors.remove(&mon_id);
                        }
                        if let Some(slot) = self.mailboxes.get_mut(&entry.dest_mailbox_id) {
                            slot.attached_monitors.remove(&mon_id);
                        }
                    }
                }
                let links = std::mem::take(&mut dead.links);
                let incoming = std::mem::take(&mut dead.incoming_monitors);
                let stop_waiters = std::mem::take(&mut dead.stop_waiters);
                let gen_id = dead.generation;
                drop(dead);
                self.drain_dropped_mailboxes();
                (links, incoming, stop_waiters, gen_id)
            } else {
                (BTreeSet::new(), BTreeSet::new(), Vec::new(), cur_id)
            };
        if old_gen != cur_id {
            self.release_old_process_slot();
        }
        let cur = self.code_server.current();
        let Some(main_fn) = cur.main_fn else {
            let defect = self.build_proc_defect(
                0,
                "new code generation has no main entry".to_string(),
                None,
                0,
                None,
            );
            self.root_outcome = Some(ControlledOutcome::Stopped(defect));
            return Err("new code generation has no main entry".to_string());
        };
        let new_heap = Heap::new_with_hash_key(self.root_limits.heap_size, self.root_hash_key);
        let built = crate::build_main_entry_stack(
            cur.image(),
            main_fn,
            &cur.actors_by_name,
            &cur.external_actors,
            &new_heap,
            self.host,
            self.root_limits,
        );
        match built {
            Ok((stack, stack_bytes)) => {
                self.procs.insert(
                    0,
                    ProcessVm {
                        generation: cur_id,
                        code_swap_pending: false,
                        heap: ProcHeap::Owned(new_heap),
                        limits: self.root_limits,
                        stack,
                        stack_bytes,
                        state: ProcState::Runnable,
                        owned_mailboxes: Vec::new(),
                        trap_exits_mailboxes: Vec::new(),
                        links: prev_links,
                        outgoing_monitors: BTreeSet::new(),
                        incoming_monitors: prev_incoming_monitors,
                        stop_waiters: prev_stop_waiters,
                        budget: None,
                    },
                );
                self.scan_initial_caps();
                self.ready_queue.push_back(0);
                Ok(())
            }
            Err(defect) => {
                let msg = defect.reason.clone();
                self.root_outcome = Some(ControlledOutcome::Stopped(*defect));
                Err(msg)
            }
        }
    }

    fn replay_step(&mut self, player: &mo_host::TracePlayer) -> bool {
        while let Some(timer_id) = player.try_consume_process_wake(TRACE_WAKE_TIMER) {
            let Some(deadline) = self.timer_deadlines.remove(&timer_id) else {
                self.handle_host_error(
                    0,
                    mo_host::HostError::Bug {
                        reason: "trace replay diverged from recorded host operation",
                        detail: Some(format!("recorded timer {timer_id} is not active")),
                    },
                );
                return true;
            };
            if let Some(event) = self.timers.remove(&(deadline, timer_id)) {
                self.fire_timer_event(timer_id, event);
            }
            if self.root_outcome.is_some() {
                return true;
            }
        }
        self.poll_fake_http_waiters();
        if !self.procs.contains_key(&0) {
            return true;
        }
        let pid = match player.consume_process_wake(TRACE_WAKE_STEP) {
            Ok(pid) => pid,
            Err(err) => {
                self.handle_host_error(0, err);
                return true;
            }
        };
        let Some(pos) = self.ready_queue.iter().position(|&p| p == pid) else {
            self.handle_host_error(
                0,
                mo_host::HostError::Bug {
                    reason: "trace replay diverged from recorded host operation",
                    detail: Some(format!("recorded process p{pid} is not runnable")),
                },
            );
            return true;
        };
        self.ready_queue.remove(pos);
        if !self.procs.contains_key(&pid) {
            return false;
        }
        self.run_process_slice(pid);
        self.drain_dropped_mailboxes();
        self.poll_fake_http_waiters();
        true
    }

    pub(super) fn drain_children(&mut self, timeout: Duration) {
        let deadline = std::time::Instant::now() + timeout;
        while !self.procs.is_empty() && std::time::Instant::now() < deadline {
            self.drain_dropped_mailboxes();
            self.drain_io_completions();
            self.poll_fake_http_waiters();
            self.fire_due_timers();
            if let Some(pid) = self.pop_next_ready() {
                if !self.procs.contains_key(&pid) {
                    continue;
                }
                self.run_process_slice(pid);
                self.drain_dropped_mailboxes();
                continue;
            }
            if self.timers.is_empty() && self.driver.in_flight_io() == 0 {
                break;
            }
            self.wait_real_event();
        }
    }

    pub(super) fn shutdown_children(&mut self) {
        if let Some(root) = self.procs.get(&0)
            && let ProcState::Waiting(
                WaitState::HostIo { cancel, .. } | WaitState::HttpAccept { cancel, .. },
            ) = &root.state
        {
            cancel.store(true, Ordering::Release);
        }
        let mut child_pids: Vec<u64> = self.procs.keys().copied().filter(|&pid| pid != 0).collect();
        child_pids.sort_unstable();
        for &pid in &child_pids {
            if let Some(proc) = self.procs.get(&pid)
                && let ProcState::Waiting(
                    WaitState::HostIo { cancel, .. } | WaitState::HttpAccept { cancel, .. },
                ) = &proc.state
            {
                cancel.store(true, Ordering::Release);
            }
        }
        for pid in child_pids {
            if self.procs.contains_key(&pid) {
                self.terminate_process(pid, ExitReason::Killed);
            }
        }
        let root_mboxes: Vec<u64> = self
            .procs
            .get(&0)
            .map(|p| p.owned_mailboxes.clone())
            .unwrap_or_default();
        for mbox_id in root_mboxes {
            self.close_mailbox(mbox_id);
        }
        self.drain_dropped_mailboxes();
    }

    fn root_deadlock_defect(&self) -> ControlledOutcome {
        ControlledOutcome::Stopped(self.build_proc_defect(
            0,
            "internal error: scheduler deadlock".to_string(),
            None,
            0,
            None,
        ))
    }

    fn check_cancelled(&mut self) -> bool {
        if let Some(ref mut keep) = self.keep_running
            && !keep()
        {
            return true;
        }
        false
    }

    fn pop_next_ready(&mut self) -> Option<u64> {
        if self.ready_queue.is_empty() {
            return None;
        }
        if let SchedulerDriver::Simulated(sim) = &mut self.driver {
            let idx = sim.pick_index(self.ready_queue.len());
            let chosen_idx = if idx != 0 {
                let target = self.ready_queue[idx];
                if sim
                    .try_inject_fault(|| format!("schedule(p{target})"))
                    .is_some()
                {
                    sim.log(format!("sched p{target}"));
                    idx
                } else {
                    0
                }
            } else {
                0
            };
            self.ready_queue.remove(chosen_idx)
        } else {
            self.ready_queue.pop_front()
        }
    }

    fn wait_real_event(&mut self) {
        let now = self.driver.now_us();
        let next_timer_wait = self.timers.keys().next().map(|&(deadline, _)| {
            let delta = deadline.saturating_sub(now);
            Duration::from_micros(delta)
        });
        let drain_wait = self
            .pending_drain
            .as_ref()
            .map(|d| d.deadline.saturating_duration_since(Instant::now()));
        let combined_wait = match (next_timer_wait, drain_wait) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let has_cancel = self.keep_running.is_some();
        let wait_dur = match (combined_wait, has_cancel) {
            (Some(d), true) => d.min(Duration::from_millis(types::REAL_CANCEL_POLL_MS)),
            (Some(d), false) => d,
            (None, true) => Duration::from_millis(types::REAL_CANCEL_POLL_MS),
            (None, false) => Duration::from_millis(50),
        };
        let has_upgrade = self.upgrade_rx.is_some();
        let mut received = None;
        if let SchedulerDriver::Real {
            rx: Some(rx),
            in_flight,
            ..
        } = &mut self.driver
            && (*in_flight > 0 || has_upgrade)
        {
            if let Ok(RealEvent::Io(done)) = rx.recv_timeout(wait_dur) {
                *in_flight = in_flight.saturating_sub(1);
                received = Some(done);
            }
        } else if !wait_dur.is_zero() {
            std::thread::sleep(wait_dur);
        }
        if let Some(done) = received {
            self.apply_io_completion(done);
        }
    }

    fn drain_io_completions(&mut self) {
        let mut completed = Vec::new();
        if let SchedulerDriver::Real {
            rx: Some(rx),
            in_flight,
            ..
        } = &mut self.driver
        {
            while let Ok(ev) = rx.try_recv() {
                if let RealEvent::Io(done) = ev {
                    *in_flight = in_flight.saturating_sub(1);
                    completed.push(done);
                }
            }
        }
        for done in completed {
            self.apply_io_completion(done);
        }
    }

    fn apply_io_completion(&mut self, completion: IoCompletion) {
        let Some(proc) = self.procs.get_mut(&completion.pid) else {
            return;
        };
        let is_http_accept = matches!(
            &proc.state,
            ProcState::Waiting(WaitState::HttpAccept { io_id, .. }) if *io_id == completion.io_id
        );
        if is_http_accept {
            let ProcState::Waiting(WaitState::HttpAccept {
                budget,
                seed,
                child_heap_limit,
                dest_reg,
                result_ty,
                next_pc,
                arg_types,
                recorded_args,
                ..
            }) = std::mem::replace(&mut proc.state, ProcState::Runnable)
            else {
                return;
            };
            self.finish_real_http_accept(
                completion.pid,
                budget,
                seed,
                child_heap_limit,
                dest_reg,
                result_ty,
                next_pc,
                &arg_types,
                &recorded_args,
                completion.done,
            );
            return;
        }
        let matches_io = matches!(
            &proc.state,
            ProcState::Waiting(WaitState::HostIo { io_id, .. }) if *io_id == completion.io_id
        );
        if !matches_io {
            return;
        }
        let ProcState::Waiting(WaitState::HostIo {
            pending,
            dest_reg,
            next_pc,
            ..
        }) = std::mem::replace(&mut proc.state, ProcState::Runnable)
        else {
            return;
        };
        let proc_gen = proc.generation;
        let file = self.code_server.get(proc_gen).unwrap_or_else(|| self.code_server.current()).file();
        let res = finish_blocking_io(
            proc.heap.as_heap(),
            &file.types,
            *pending,
            completion.done,
        );
        match res {
            Ok(val) => {
                complete_host_op(file, proc, dest_reg, next_pc, val);
                self.ready_queue.push_back(completion.pid);
            }
            Err(err) => {
                self.handle_host_error(completion.pid, err);
            }
        }
    }

    fn run_process_slice(&mut self, pid: u64) {
        let completing = match self.procs.get(&pid) {
            Some(p) => match p.state {
                ProcState::Runnable => None,
                ProcState::CompletingReceive {
                    mailbox_id,
                    want_signals,
                    dest_reg,
                    result_ty,
                    next_pc,
                } => Some((mailbox_id, want_signals, dest_reg, result_ty, next_pc)),
                ProcState::Waiting(_) => return,
            },
            None => return,
        };
        if let Some((mailbox_id, want_signals, dest_reg, result_ty, next_pc)) = completing {
            if let Some(p) = self.procs.get_mut(&pid) {
                p.state = ProcState::Runnable;
            }
            if !self.complete_pending_receive(
                pid,
                mailbox_id,
                want_signals,
                dest_reg,
                result_ty,
                next_pc,
            ) {
                return;
            }
        }

        if pid != 0
            && let Some((false, mboxes)) = self
                .procs
                .get(&pid)
                .map(|p| (p.code_swap_pending, p.owned_mailboxes.clone()))
            && let SchedulerDriver::Simulated(sim) = &mut self.driver
            && sim.config.code_swap_rate_pct > 0
            && (sim.next_u64() % 100) < u64::from(sim.config.code_swap_rate_pct)
            && sim
                .try_inject_fault(|| format!("code_swap(p{pid})"))
                .is_some()
        {
            sim.log(format!("code_swap p{pid}"));
            if let Some(p) = self.procs.get_mut(&pid) {
                p.code_swap_pending = true;
            }
            for mbox_id in mboxes {
                let _ = self.try_enqueue_signal(mbox_id, SignalKind::CodeSwap);
            }
        }

        let is_concurrent = self.live_children > 0 || self.driver.is_simulated();
        let reductions = if !is_concurrent {
            None
        } else if let SchedulerDriver::Simulated(sim) = &mut self.driver {
            if sim.config.enable_jitter && self.live_children > 0 {
                let jitter =
                    SIM_JITTER_MIN_REDUCTIONS + (sim.next_u64() % SIM_JITTER_SPAN_REDUCTIONS);
                if sim
                    .try_inject_fault(|| format!("jitter(p{pid},budget={jitter})"))
                    .is_some()
                {
                    sim.log(format!("run p{pid} budget={jitter}"));
                    Some(jitter)
                } else {
                    sim.log(format!("run p{pid} budget={MO_LIMIT_PROCESS_REDUCTIONS}"));
                    Some(MO_LIMIT_PROCESS_REDUCTIONS)
                }
            } else {
                sim.log(format!("run p{pid} budget={MO_LIMIT_PROCESS_REDUCTIONS}"));
                Some(MO_LIMIT_PROCESS_REDUCTIONS)
            }
        } else {
            Some(MO_LIMIT_PROCESS_REDUCTIONS)
        };
        let offload_io = self.live_children > 0 && !self.driver.is_simulated();
        let Some(mut proc) = self.procs.remove(&pid) else {
            return;
        };

        let pause_at_step = self.rewind_target.as_ref().map(|r| r.step);
        let inspect_target = self.rewind_target.as_ref().and_then(|r| r.inspect.clone());

        let (step_outcome, next_total_steps, work_left, captured) = {
            let img = self
                .code_server
                .get(proc.generation)
                .unwrap_or_else(|| self.code_server.current())
                .image();
            let observer = if pid == 0 {
                self.observer.as_deref_mut()
            } else {
                None
            };
            let mut ctx = ExecCtx {
                file: &img.file,
                decoded: &img.decoded,
                constants: &img.constants,
                captureless: &img.captureless_closures,
                globals: Globals::ReadOnly(&img.globals),
                heap: proc.heap.as_heap(),
                host: self.host,
                limits: proc.limits,
                stack: &mut proc.stack,
                stack_bytes: &mut proc.stack_bytes,
                work_remaining: self.work_remaining,
                reductions_left: reductions,
                can_suspend: true,
                offload_blocking_io: offload_io,
                keep_running: self.keep_running.as_deref_mut(),
                trace: img.trace.as_ref(),
                observer,
                pause_at_step,
                steps_done: self.total_steps,
                captured: None,
                inspect_target,
                inspected: None,
            };
            let outcome = ctx.run_step();
            let rew = ctx.captured.take().map(|snapshot| {
                let inspected = ctx.inspected.take();
                let value = ctx
                    .inspect_target
                    .as_ref()
                    .and_then(|(name, _)| ctx.capture_local(name));
                RewindCapture {
                    snapshot,
                    inspected,
                    value,
                }
            });
            (outcome, ctx.steps_done, ctx.work_remaining, rew)
        };
        self.total_steps = next_total_steps;
        self.work_remaining = work_left;

        self.procs.insert(pid, proc);
        self.drain_dropped_mailboxes();

        if let Some(cap) = captured {
            self.rewind_captured = Some(cap);
            return;
        }

        match step_outcome {
            StepOutcome::Yielded => {
                self.advance_sim_time_by(SIM_PREEMPT_TICK_US);
                if self.procs.contains_key(&pid) {
                    self.ready_queue.push_back(pid);
                }
            }
            StepOutcome::ProcessOp(req) => {
                if self.should_upgrade_to_multicore(&req) {
                    let outcome = multicore::run_from_single_core(self, pid, req);
                    self.root_outcome = Some(outcome);
                } else {
                    self.handle_process_op(pid, req);
                }
            }
            StepOutcome::ClockSleep(req) => {
                self.handle_clock_sleep(pid, req);
            }
            StepOutcome::BlockingIo(suspend) => {
                self.handle_blocking_io(pid, suspend);
            }
            StepOutcome::Done(outcome) => {
                self.handle_process_done(pid, outcome);
            }
        }
    }

    fn handle_process_done(&mut self, pid: u64, outcome: ControlledOutcome) {
        if pid == 0 {
            if matches!(outcome, ControlledOutcome::Returned(_))
                && self
                    .procs
                    .get(&0)
                    .is_some_and(|p| p.generation != self.code_server.current_id())
                && self.code_server.current().main_fn.is_some()
            {
                let _ = self.reenter_main_in_current();
                return;
            }
            let final_outcome = match outcome {
                ControlledOutcome::Cancelled if self.work_remaining == Some(0) => {
                    let defect = self.build_proc_defect(
                        0,
                        "internal error: instruction budget exhausted".to_string(),
                        None,
                        0,
                        None,
                    );
                    ControlledOutcome::Stopped(defect)
                }
                other => other,
            };
            self.root_outcome = Some(final_outcome);
            return;
        }

        let reason = match outcome {
            ControlledOutcome::Returned(_) => ExitReason::Normal,
            ControlledOutcome::Failed(defect) => {
                let msg = defect.detail.unwrap_or(defect.reason);
                ExitReason::stopped(msg)
            }
            ControlledOutcome::Stopped(defect) => {
                if defect.limit_name == Some("--max-heap")
                    || defect.reason.contains("running out of memory")
                {
                    ExitReason::OutOfMemory
                } else if let Some(detail) = defect.detail {
                    ExitReason::stopped(detail)
                } else {
                    ExitReason::stopped(defect.reason)
                }
            }
            ControlledOutcome::Cancelled => {
                if self.work_remaining == Some(0) {
                    let defect = self.build_proc_defect(
                        pid,
                        "internal error: instruction budget exhausted".to_string(),
                        None,
                        0,
                        None,
                    );
                    self.root_outcome = Some(ControlledOutcome::Stopped(defect));
                    return;
                }
                if self.check_cancelled() {
                    self.root_outcome = Some(ControlledOutcome::Cancelled);
                    return;
                }
                ExitReason::WorkLimit
            }
        };
        self.terminate_process(pid, reason);
    }

    fn handle_blocking_io(&mut self, pid: u64, mut suspend: BlockingIoSuspend) {
        let Some(work) = suspend.pending.take_work() else {
            self.ready_queue.push_back(pid);
            return;
        };
        let io_id = self.next_io_id;
        self.next_io_id += 1;
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.state = ProcState::Waiting(WaitState::HostIo {
                io_id,
                pending: Box::new(suspend.pending),
                cancel: suspend.cancel,
                dest_reg: suspend.dest_reg,
                next_pc: suspend.next_pc,
            });
        }
        self.driver.submit_io(pid, io_id, work);
    }

    fn handle_clock_sleep(&mut self, pid: u64, req: ClockSleepRequest) {
        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        if let Some(player) = self.host.trace_player() {
            let res = {
                let Some(proc) = self.procs.get(&pid) else {
                    return;
                };
                player.replay_host_call(
                    proc.heap.as_heap(),
                    &self.file_for_gen(proc_gen).types,
                    HostOpId::ClockSleep,
                    req.result_ty,
                )
            };
            if let Err(err) = res {
                self.handle_host_error(pid, err);
                return;
            }
            if !self.trace_scheduling || req.duration_us == 0 {
                let _ = clock_advance_fake(&req.clock_val, req.duration_us);
                self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
                return;
            }
            let deadline = self.driver.now_us().saturating_add(req.duration_us as u64);
            let timer_id = self.schedule_timer(
                deadline,
                TimerEvent::SleepWake {
                    pid,
                    clock_val: None,
                    target_fake_time_us: None,
                    dest_reg: req.dest_reg,
                    next_pc: req.next_pc,
                },
            );
            if let Some(proc) = self.procs.get_mut(&pid) {
                proc.state = ProcState::Waiting(WaitState::Sleep { timer_id });
            }
            return;
        }

        let validated = clock_sleep_validate(&req.clock_val, req.duration_us);
        if let Some(recorder) = self.host.trace_recorder() {
            let rec_res = validated
                .as_ref()
                .map(|_| Value::Unit)
                .map_err(clone_host_error);
            recorder.record_host_op(
                &self.file_for_gen(proc_gen).types,
                HostOpId::ClockSleep,
                req.result_ty,
                &req.arg_types,
                &[req.clock_val.clone(), Value::Duration(req.duration_us)],
                &rec_res,
            );
        }
        let is_fake = match validated {
            Ok(kind) => kind == mo_host::ClockSleepKind::Fake,
            Err(err) => {
                self.handle_host_error(pid, err);
                return;
            }
        };
        if is_fake {
            self.host.register_fake_clock(&req.clock_val);
        }
        if req.duration_us == 0 {
            self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
            return;
        }
        if is_fake && !self.driver.is_simulated() {
            if let Err(err) = clock_advance_fake(&req.clock_val, req.duration_us) {
                self.handle_host_error(pid, err);
                return;
            }
            self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
            return;
        }
        let target_fake_time_us = if is_fake && !self.driver.is_simulated() {
            clock_fake_now(&req.clock_val).map(|now| now.saturating_add(req.duration_us))
        } else {
            None
        };
        let deadline = self.driver.now_us().saturating_add(req.duration_us as u64);
        let timer_id = self.schedule_timer(
            deadline,
            TimerEvent::SleepWake {
                pid,
                clock_val: target_fake_time_us.map(|_| req.clock_val),
                target_fake_time_us,
                dest_reg: req.dest_reg,
                next_pc: req.next_pc,
            },
        );
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.state = ProcState::Waiting(WaitState::Sleep { timer_id });
        }
    }

    pub(super) fn terminate_process(&mut self, initial_pid: u64, initial_reason: ExitReason) {
        let mut queue = VecDeque::new();
        queue.push_back((initial_pid, initial_reason));
        while let Some((dead_pid, reason)) = queue.pop_front() {
            if dead_pid == 0 && self.root_outcome.is_none() {
                let defect = self.build_proc_defect(
                    0,
                    format!("linked process exited: {}", reason.describe()),
                    None,
                    0,
                    None,
                );
                self.root_outcome = Some(ControlledOutcome::Stopped(defect));
            }
            let Some(mut dead) = self.procs.remove(&dead_pid) else {
                continue;
            };
            let dead_gen = dead.generation;
            self.record_exit_reason(dead_pid, reason.clone());
            if let SchedulerDriver::Simulated(sim) = &mut self.driver {
                sim.log(format!("exit p{dead_pid} reason={}", reason.describe()));
            }
            if dead_pid != 0 {
                self.live_children = self.live_children.saturating_sub(1);
                if let Some(budget) = dead.budget.take() {
                    budget.release();
                }
            }
            self.cancel_proc_wait(dead_pid, &mut dead.state);

            for mbox_id in std::mem::take(&mut dead.owned_mailboxes) {
                self.close_mailbox(mbox_id);
            }
            for mon_id in std::mem::take(&mut dead.outgoing_monitors) {
                if let Some(entry) = self.monitors.remove(&mon_id) {
                    if let Some(target) = self.procs.get_mut(&entry.target_pid) {
                        target.incoming_monitors.remove(&mon_id);
                    }
                    if let Some(slot) = self.mailboxes.get_mut(&entry.dest_mailbox_id) {
                        slot.attached_monitors.remove(&mon_id);
                    }
                }
            }
            for mon_id in std::mem::take(&mut dead.incoming_monitors) {
                if let Some(entry) = self.monitors.remove(&mon_id) {
                    if let Some(watcher) = self.procs.get_mut(&entry.watcher_pid) {
                        watcher.outgoing_monitors.remove(&mon_id);
                    }
                    if let Some(slot) = self.mailboxes.get_mut(&entry.dest_mailbox_id) {
                        slot.attached_monitors.remove(&mon_id);
                    }
                    if let Err(overflow_pid) = self.try_enqueue_signal(
                        entry.dest_mailbox_id,
                        SignalKind::Down {
                            monitor_id: mon_id,
                            target_pid: dead_pid,
                            reason: reason.clone(),
                        },
                    ) {
                        self.enqueue_overflow_victim(&mut queue, overflow_pid);
                    }
                }
            }
            for waiter in dead.stop_waiters.drain(..) {
                self.cancel_timer(waiter.timer_id);
                let waiting = self.procs.get(&waiter.caller_pid).is_some_and(|p| {
                    matches!(
                        p.state,
                        ProcState::Waiting(WaitState::Stopping { timer_id, .. })
                            if timer_id == waiter.timer_id
                    )
                });
                if waiting {
                    if let Some(caller) = self.procs.get_mut(&waiter.caller_pid) {
                        caller.state = ProcState::Runnable;
                    }
                    self.finish_ok_unit(
                        waiter.caller_pid,
                        waiter.dest_reg,
                        waiter.result_ty,
                        waiter.next_pc,
                    );
                }
            }
            for linked_pid in std::mem::take(&mut dead.links) {
                let trap_mbox = if let Some(linked) = self.procs.get_mut(&linked_pid) {
                    linked.links.remove(&dead_pid);
                    linked
                        .active_trap_mailbox()
                        .filter(|id| self.mailboxes.contains_key(id))
                } else {
                    continue;
                };
                if let Some(mbox_id) = trap_mbox {
                    if let Err(overflow_pid) = self.try_enqueue_signal(
                        mbox_id,
                        SignalKind::Exit {
                            from_pid: dead_pid,
                            reason: reason.clone(),
                        },
                    ) {
                        self.enqueue_overflow_victim(&mut queue, overflow_pid);
                    }
                } else if reason != ExitReason::Normal {
                    queue.push_back((linked_pid, reason.clone()));
                }
            }
            drop(dead);
            self.drain_dropped_mailboxes();
            if dead_gen != self.code_server.current_id() {
                self.release_old_process_slot();
            }
        }
    }

    fn enqueue_overflow_victim(
        &mut self,
        queue: &mut VecDeque<(u64, ExitReason)>,
        overflow_pid: u64,
    ) {
        if overflow_pid == 0 {
            if self.root_outcome.is_none() {
                let defect = self.build_proc_defect(
                    0,
                    "mailbox signal queue limit exceeded".to_string(),
                    None,
                    mo_def::limits::MO_LIMIT_PROCESS_MAILBOX_SIGNALS as usize,
                    None,
                );
                self.root_outcome = Some(ControlledOutcome::Stopped(defect));
            }
        } else {
            queue.push_back((overflow_pid, ExitReason::OutOfMemory));
        }
    }

    fn cancel_proc_wait(&mut self, pid: u64, state: &mut ProcState) {
        let prev = std::mem::replace(state, ProcState::Runnable);
        let ProcState::Waiting(wait) = prev else {
            return;
        };
        match wait {
            WaitState::Receive {
                mailbox_id,
                timer_id,
            } => {
                self.cancel_timer(timer_id);
                if let Some(slot) = self.mailboxes.get_mut(&mailbox_id) {
                    slot.recv_waiter = None;
                }
            }
            WaitState::SendWait {
                mailbox_id,
                waiter_id,
                timer_id,
            } => {
                self.cancel_timer(timer_id);
                if let Some(slot) = self.mailboxes.get_mut(&mailbox_id) {
                    slot.send_waiters.retain(|w| w.waiter_id != waiter_id);
                }
            }
            WaitState::Sleep { timer_id } | WaitState::HttpBackoff { timer_id } => {
                self.cancel_timer(timer_id);
            }
            WaitState::Stopping {
                target_pid,
                timer_id,
            } => {
                self.cancel_timer(timer_id);
                if let Some(target) = self.procs.get_mut(&target_pid) {
                    target
                        .stop_waiters
                        .retain(|w| !(w.caller_pid == pid && w.timer_id == timer_id));
                }
            }
            WaitState::HostIo { cancel, .. } | WaitState::HttpAccept { cancel, .. } => {
                cancel.store(true, Ordering::Release);
            }
            WaitState::HttpFake { timer_id, .. } => {
                self.cancel_timer(timer_id);
                self.fake_http_waiters.retain(|&p| p != pid);
            }
        }
    }

    fn record_exit_reason(&mut self, pid: u64, reason: ExitReason) {
        if self.last_exit_reasons.len() >= MO_LIMIT_PROCESS_EXIT_HISTORY as usize
            && let Some(oldest) = self.exit_history_order.pop_front()
        {
            self.last_exit_reasons.remove(&oldest);
        }
        self.last_exit_reasons.insert(pid, reason);
        self.exit_history_order.push_back(pid);
    }

    pub(super) fn schedule_timer(&mut self, deadline_us: u64, event: TimerEvent) -> u64 {
        let timer_id = self.next_timer_id;
        self.next_timer_id += 1;
        self.timers.insert((deadline_us, timer_id), event);
        self.timer_deadlines.insert(timer_id, deadline_us);
        timer_id
    }

    pub(super) fn cancel_timer(&mut self, timer_id: u64) {
        if let Some(deadline) = self.timer_deadlines.remove(&timer_id) {
            self.timers.remove(&(deadline, timer_id));
        }
    }

    fn fire_due_timers(&mut self) {
        let now = self.driver.now_us();
        loop {
            let due: Vec<(u64, u64)> = self
                .timers
                .keys()
                .take_while(|&&(deadline, _)| deadline <= now)
                .copied()
                .collect();
            if due.is_empty() {
                break;
            }
            let key = if due.len() > 1
                && let SchedulerDriver::Simulated(sim) = &mut self.driver
                && sim.config.enable_timer_storms
            {
                let idx = sim.pick_index(due.len());
                if idx != 0 {
                    let chosen = due[idx];
                    if sim
                        .try_inject_fault(|| format!("timer_storm(t{})", chosen.1))
                        .is_some()
                    {
                        sim.log(format!("timer_storm t{}", chosen.1));
                        chosen
                    } else {
                        due[0]
                    }
                } else {
                    due[0]
                }
            } else {
                due[0]
            };
            let (_, timer_id) = key;
            self.timer_deadlines.remove(&timer_id);
            let Some(event) = self.timers.remove(&key) else {
                continue;
            };
            if self.trace_scheduling
                && let Some(recorder) = self.host.trace_recorder()
            {
                recorder.record_process_wake(TRACE_WAKE_TIMER, timer_id);
            }
            self.fire_timer_event(timer_id, event);
        }
    }

    fn fire_timer_event(&mut self, timer_id: u64, event: TimerEvent) {
        match event {
            TimerEvent::ReceiveTimeout {
                pid,
                mailbox_id,
                dest_reg,
                result_ty,
                next_pc,
            } => {
                let still_waiting = self.procs.get(&pid).is_some_and(|p| {
                    matches!(
                        p.state,
                        ProcState::Waiting(WaitState::Receive { timer_id: id, .. })
                            if id == timer_id
                    )
                });
                if !still_waiting {
                    return;
                }
                if let Some(slot) = self.mailboxes.get_mut(&mailbox_id) {
                    slot.recv_waiter = None;
                }
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = ProcState::Runnable;
                }
                self.finish_recv_err(pid, dest_reg, result_ty, next_pc, RECV_ERR_TIMED_OUT);
            }
            TimerEvent::SendWaitTimeout {
                pid,
                mailbox_id,
                waiter_id,
                dest_reg,
                result_ty,
                next_pc,
            } => {
                let still_waiting = self.procs.get(&pid).is_some_and(|p| {
                    matches!(
                        p.state,
                        ProcState::Waiting(WaitState::SendWait {
                            waiter_id: wid,
                            timer_id: id,
                            ..
                        }) if wid == waiter_id && id == timer_id
                    )
                });
                if !still_waiting {
                    return;
                }
                if let Some(slot) = self.mailboxes.get_mut(&mailbox_id) {
                    slot.send_waiters.retain(|w| w.waiter_id != waiter_id);
                }
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = ProcState::Runnable;
                }
                self.finish_send_err(pid, dest_reg, result_ty, next_pc, SEND_ERR_FULL);
            }
            TimerEvent::SleepWake {
                pid,
                clock_val,
                target_fake_time_us,
                dest_reg,
                next_pc,
            } => {
                let still_waiting = self.procs.get(&pid).is_some_and(|p| {
                    matches!(
                        p.state,
                        ProcState::Waiting(WaitState::Sleep { timer_id: id }) if id == timer_id
                    )
                });
                if !still_waiting {
                    return;
                }
                if let (Some(clock), Some(target)) = (clock_val, target_fake_time_us)
                    && let Err(err) = clock_advance_fake_to(&clock, target)
                {
                    self.handle_host_error(pid, err);
                    return;
                }
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = ProcState::Runnable;
                }
                self.finish_op_ok(pid, dest_reg, next_pc, Value::Unit);
            }
            TimerEvent::StopEscalation { target_pid } => {
                if self.procs.contains_key(&target_pid) {
                    self.terminate_process(target_pid, ExitReason::Killed);
                }
            }
            TimerEvent::HttpWaitTimeout {
                pid,
                waiter_id,
                dest_reg,
                result_ty,
                next_pc,
            } => {
                let still_waiting = self.procs.get(&pid).is_some_and(|p| {
                    matches!(
                        p.state,
                        ProcState::Waiting(WaitState::HttpFake {
                            waiter_id: wid,
                            timer_id: tid,
                            ..
                        }) if wid == waiter_id && tid == timer_id
                    )
                });
                if !still_waiting {
                    return;
                }
                self.fake_http_waiters.retain(|&p| p != pid);
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = ProcState::Runnable;
                }
                self.finish_http_err(
                    pid,
                    dest_reg,
                    result_ty,
                    next_pc,
                    &mo_host::http_server::HttpServerErr::TimedOut,
                );
            }
            TimerEvent::HttpCapacityBackoff {
                pid,
                dest_reg,
                result_ty,
                next_pc,
                arg_types,
                recorded_args,
            } => {
                let still_waiting = self.procs.get(&pid).is_some_and(|p| {
                    matches!(
                        p.state,
                        ProcState::Waiting(WaitState::HttpBackoff { timer_id: tid }) if tid == timer_id
                    )
                });
                if !still_waiting {
                    return;
                }
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = ProcState::Runnable;
                }
                self.finish_http_err_recorded(
                    pid,
                    dest_reg,
                    result_ty,
                    next_pc,
                    &mo_host::http_server::HttpServerErr::TooManyConnections,
                    Some((&arg_types, &recorded_args)),
                );
            }
        }
    }
}

fn clone_host_error(err: &mo_host::HostError) -> mo_host::HostError {
    match err {
        mo_host::HostError::Bug { reason, detail } => mo_host::HostError::Bug {
            reason,
            detail: detail.clone(),
        },
        mo_host::HostError::Internal { reason } => mo_host::HostError::Internal { reason },
        mo_host::HostError::OutOfMemory { value_bytes_limit } => mo_host::HostError::OutOfMemory {
            value_bytes_limit: *value_bytes_limit,
        },
        mo_host::HostError::UnimplementedCapability(cap) => {
            mo_host::HostError::UnimplementedCapability(*cap)
        }
    }
}

#[expect(
    clippy::expect_used,
    reason = "process completing a host operation always has an active call frame"
)]
pub(super) fn complete_host_op(
    file: &BytecodeFile,
    proc: &mut ProcessVm<'_>,
    dest_reg: u32,
    next_pc: u32,
    val: Value,
) {
    let (fn_idx, base) = {
        let f = proc.stack.frames.last().expect("active call frame");
        (f.function, f.base)
    };
    let fn_def = &file.functions[fn_idx as usize];
    let r = dest_reg as usize;
    let is_ref = file.types.is_reference(fn_def.register_types[r]);
    let idx = base + r;
    proc.stack.regs[idx] = val;
    proc.stack.states[idx] = if is_ref {
        RegState::Owned
    } else {
        RegState::Value
    };
    proc.stack.frames.last_mut().expect("active call frame").pc = next_pc;
}

#[cfg(test)]
#[path = "../vopr_tests.rs"]
mod vopr_tests;
