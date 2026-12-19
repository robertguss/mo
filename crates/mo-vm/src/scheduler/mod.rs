mod coord;
mod driver;
mod events;
mod http;
mod invariants;
mod mailbox;
mod ops;
mod sim;
mod types;
mod upgrade;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use mo_bytecode::{BytecodeFile, Capability};
use mo_def::limits::{
    MO_DEFAULT_STACK_SIZE, MO_LIMIT_ACTOR_CALL_TIMEOUT_MS, MO_LIMIT_PROCESS_REDUCTIONS,
    MO_LIMIT_PROCESS_SIM_STEPS,
};
use mo_heap::{Heap, HeapBudget, HeapObj, Value};
use mo_host::trace::{TRACE_WAKE_STEP, TRACE_WAKE_TIMER};
use mo_host::{BlockingIoWork, HostContext, WorkerHost};

use crate::code_server::{CodeGeneration, CodeServer, SharedCodeGen};
use crate::rewind::{self, RewindRun, StepSnapshot};
use crate::upgrade_bridge::CodeUpgradeReceiver;
use crate::{
    CallObserver, ControlledOutcome, Engine, ExecCtx, Globals, Image, Limits, Outcome, RegState,
    VmStack,
};

pub use sim::{SimConfig, SimFaultEvent, SimReport, SimTraceEvent};
pub use types::make_simulated_processes_capability;
pub(crate) use types::{
    BlockingIoSuspend, ClockSleepRequest, ProcessOpRequest, ProcessesCap, SimCallSuspend,
    StepOutcome, is_process_host_op, make_real_processes_capability,
};

use coord::CoordState;
use driver::{ExecDriver, RealHub, SimState, WorkSliceReserve};
use sim::SimDriver;
use types::{
    ExitReason, LocalProc, LocalProcState, LocalWait, ProcHeap, REAL_CANCEL_POLL_MS, RewindCapture,
    RewindTarget, SIM_JITTER_MIN_REDUCTIONS, SIM_JITTER_SPAN_REDUCTIONS, SIM_PREEMPT_TICK_US,
    SignalKind, SpawnJob, TimerEvent, WorkerEvent,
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

pub(crate) struct WorkerRuntime<'a, 'k, 'f> {
    pub(crate) worker_id: usize,
    pub(crate) scheduler_id: u64,
    pub(crate) engine: Engine,
    pub(crate) code_server: CodeServer<'a>,
    pub(crate) upgrade_rx: Option<CodeUpgradeReceiver>,
    pub(crate) host: &'a mut HostContext,
    pub(crate) root_limits: Limits,
    pub(crate) root_budget: HeapBudget,
    pub(crate) root_hash_key: [u64; 2],
    pub(crate) keep_running: Option<&'k mut (dyn FnMut() -> bool + 'f)>,
    pub(crate) observer: Option<&'a mut CallObserver>,
    pub(crate) driver: ExecDriver,
    pub(crate) forced_sim: bool,
    pub(crate) trace_scheduling: bool,
    pub(crate) procs: HashMap<u64, LocalProc<'a>>,
    pub(crate) active_main_pid: u64,
    pub(crate) ready: VecDeque<u64>,
    pub(crate) dropped_mailboxes: Rc<RefCell<Vec<u64>>>,
    pub(crate) timers: BTreeMap<(u64, u64), TimerEvent>,
    pub(crate) timer_deadlines: HashMap<u64, u64>,
    pub(crate) fake_http_waiters: Vec<u64>,
    pub(crate) root_outcome: Option<ControlledOutcome>,
    pub(crate) rewind_target: Option<RewindTarget>,
    pub(crate) rewind_captured: Option<RewindCapture>,
    pub(crate) idle_marked: bool,
}

pub(crate) struct RunRootRequest<'a, 'k, 'f> {
    pub(crate) image: &'a Image,
    pub(crate) engine: Engine,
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
    pub(crate) actor_call_timeout: Option<Duration>,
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
    pub(crate) actor_call_timeout: Option<Duration>,
}

pub(crate) fn run_root_upgradable(
    req: RunRootUpgradableRequest<'_, '_, '_>,
) -> (ControlledOutcome, u64) {
    let mut rt = WorkerRuntime::new_upgradable(req);
    rt.scan_initial_caps();
    let outcome = rt
        .run_loop()
        .unwrap_or(ControlledOutcome::Returned(Value::Unit));
    if matches!(outcome, ControlledOutcome::Returned(_))
        && rt
            .host
            .http_drain_flag()
            .is_some_and(|d| d.load(Ordering::Acquire))
    {
        rt.drain_children(Duration::from_secs(5));
    }
    if let Some(rx) = rt.upgrade_rx.take() {
        rx.wake.clear_waker();
    }
    rt.shutdown_all();
    let total_steps = rt.driver.total_steps();
    (outcome, total_steps)
}

pub(crate) fn run_root(
    req: RunRootRequest<'_, '_, '_>,
) -> (ControlledOutcome, u64, Option<SimReport>) {
    let mut rt = WorkerRuntime::new(req, None);
    rt.scan_initial_caps();
    let outcome = rt
        .run_loop()
        .unwrap_or(ControlledOutcome::Returned(Value::Unit));
    if matches!(outcome, ControlledOutcome::Returned(_))
        && rt
            .host
            .http_drain_flag()
            .is_some_and(|d| d.load(Ordering::Acquire))
    {
        rt.drain_children(Duration::from_secs(5));
    }
    rt.shutdown_all();
    let total_steps = rt.driver.total_steps();
    let report = match rt.driver {
        ExecDriver::Sim(state) if state.sim.config.record_trace => Some(state.sim.into_report()),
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
        engine: Engine::Vm,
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
        actor_call_timeout: None,
    };
    let target = RewindTarget {
        step: target_step,
        inspect: inspect.map(|(n, p)| (n.to_string(), p.map(str::to_string))),
    };
    let mut rt = WorkerRuntime::new(req, Some(target));
    rt.scan_initial_caps();
    let controlled = rt
        .run_loop()
        .unwrap_or(ControlledOutcome::Returned(Value::Unit));
    let step = rt.driver.total_steps();
    let cursor = rt
        .host
        .trace_player()
        .map_or(0, |player| player.events_consumed());
    let captured = rt.rewind_captured.take();
    let outcome_defect = if matches!(controlled, ControlledOutcome::Cancelled) {
        Some(rt.build_proc_defect(
            0,
            "out of work: instruction budget exhausted".to_string(),
            None,
            0,
            None,
        ))
    } else {
        None
    };
    rt.shutdown_all();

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
        ControlledOutcome::Cancelled => Outcome::Stopped(
            outcome_defect.unwrap_or_else(|| unreachable!("Cancelled builds outcome_defect")),
        ),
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

impl<'a, 'k, 'f> WorkerRuntime<'a, 'k, 'f> {
    fn new(req: RunRootRequest<'a, 'k, 'f>, rewind_target: Option<RewindTarget>) -> Self {
        let RunRootRequest {
            image,
            engine,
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
            actor_call_timeout,
        } = req;
        let scheduler_id = NEXT_SCHEDULER_ID.fetch_add(1, Ordering::Relaxed);
        let root_budget = root_heap.budget().clone();
        let root_hash_key = root_heap.hash_key();
        let forced_sim = sim_config.is_some();
        let allow_multi = !forced_sim
            && rewind_target.is_none()
            && observer.is_none()
            && host.trace_player().is_none()
            && host.trace_recorder().is_none();
        let max_workers = if allow_multi {
            scheduler_workers.max(1)
        } else {
            1
        };
        let timeout = actor_call_timeout
            .unwrap_or_else(|| Duration::from_millis(MO_LIMIT_ACTOR_CALL_TIMEOUT_MS));
        let coord = CoordState::new(1, max_workers, root_budget.clone());
        let driver = match sim_config {
            Some(cfg) => ExecDriver::new_sim(coord, SimDriver::with_config(cfg), work_remaining),
            None => ExecDriver::new_real(RealHub::new(max_workers, work_remaining, coord, timeout)),
        };
        let mut procs = HashMap::new();
        procs.insert(
            0,
            LocalProc {
                generation: 1,
                heap: ProcHeap::Borrowed(root_heap),
                limits,
                stack,
                stack_bytes,
                state: LocalProcState::Runnable,
            },
        );
        let mut ready = VecDeque::new();
        ready.push_back(0);
        Self {
            worker_id: 0,
            scheduler_id,
            engine,
            code_server: CodeServer::single(image),
            upgrade_rx: None,
            host,
            root_limits: limits,
            root_budget,
            root_hash_key,
            keep_running,
            observer,
            driver,
            forced_sim,
            trace_scheduling: false,
            procs,
            active_main_pid: 0,
            ready,
            dropped_mailboxes: Rc::new(RefCell::new(Vec::new())),
            timers: BTreeMap::new(),
            timer_deadlines: HashMap::new(),
            fake_http_waiters: Vec::new(),
            root_outcome: None,
            rewind_target,
            rewind_captured: None,
            idle_marked: false,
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
            actor_call_timeout,
        } = req;
        let scheduler_id = NEXT_SCHEDULER_ID.fetch_add(1, Ordering::Relaxed);
        let root_budget = root_heap.budget().clone();
        let root_hash_key = root_heap.hash_key();
        let cur_gen_id = code_server.current_id();
        let engine = code_server.current().image().engine();
        let allow_multi = host.trace_player().is_none() && host.trace_recorder().is_none();
        let max_workers = if allow_multi {
            scheduler_workers.max(1)
        } else {
            1
        };
        let timeout = actor_call_timeout
            .unwrap_or_else(|| Duration::from_millis(MO_LIMIT_ACTOR_CALL_TIMEOUT_MS));
        let coord = CoordState::new(cur_gen_id, max_workers, root_budget.clone());
        let hub = RealHub::new(max_workers, None, coord, timeout);
        let wakes_for_upgrade = Arc::clone(&hub.wakes);
        upgrade_rx.wake.set_waker(move || {
            wakes_for_upgrade[0].nudge();
        });
        let mut procs = HashMap::new();
        procs.insert(
            0,
            LocalProc {
                generation: cur_gen_id,
                heap: ProcHeap::Owned(root_heap),
                limits,
                stack,
                stack_bytes,
                state: LocalProcState::Runnable,
            },
        );
        let mut ready = VecDeque::new();
        ready.push_back(0);
        Self {
            worker_id: 0,
            scheduler_id,
            engine,
            code_server,
            upgrade_rx: Some(upgrade_rx),
            host,
            root_limits: limits,
            root_budget,
            root_hash_key,
            keep_running,
            observer: None,
            driver: ExecDriver::new_real(hub),
            forced_sim: false,
            trace_scheduling: false,
            procs,
            active_main_pid: 0,
            ready,
            dropped_mailboxes: Rc::new(RefCell::new(Vec::new())),
            timers: BTreeMap::new(),
            timer_deadlines: HashMap::new(),
            fake_http_waiters: Vec::new(),
            root_outcome: None,
            rewind_target: None,
            rewind_captured: None,
            idle_marked: false,
        }
    }

    pub(super) fn file_for_gen(&self, gen_id: u64) -> &BytecodeFile {
        self.code_server.file_for(gen_id)
    }

    pub(super) fn switch_real_to_sim(&mut self, seed: u64) {
        match &mut self.driver {
            ExecDriver::Sim(state) => {
                state.sim = SimDriver::new(seed);
            }
            ExecDriver::Real { hub } => {
                let work_remaining = hub
                    .has_work_limit
                    .then(|| hub.work_remaining.load(Ordering::Acquire));
                let total_steps = hub.total_steps.load(Ordering::Relaxed);
                let next_timer_id = hub.next_timer_id.load(Ordering::Relaxed);
                let coord = {
                    let mut st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
                    st.take_for_sim()
                };
                self.driver = ExecDriver::Sim(Box::new(SimState {
                    coord,
                    sim: SimDriver::new(seed),
                    work_remaining,
                    next_timer_id,
                    total_steps,
                }));
            }
        }
    }

    pub(super) fn maybe_start_workers(&mut self) {
        if self.worker_id != 0 {
            return;
        }
        let ExecDriver::Real { ref hub } = self.driver else {
            return;
        };
        if hub.max_workers <= 1 || hub.workers_started.load(Ordering::Acquire) {
            return;
        }
        hub.workers_started.store(true, Ordering::Release);
        let Some(worker_host) = self.host.fork_worker_host().map(Arc::new) else {
            return;
        };
        let shared_cur = SharedCodeGen::from_generation(self.code_server.current());
        let shared_old = self.code_server.old().map(SharedCodeGen::from_generation);
        {
            let mut st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.shared_current_gen = Some(Arc::clone(&shared_cur));
            st.shared_old_gen = shared_old.clone();
        }
        let mut handles = Vec::with_capacity(hub.max_workers - 1);
        for wid in 1..hub.max_workers {
            let wh = Arc::clone(&worker_host);
            let h = Arc::clone(hub);
            let cur_s = Arc::clone(&shared_cur);
            let old_s = shared_old.clone();
            let limits = self.root_limits;
            let root_budget = self.root_budget.clone();
            let root_hash_key = self.root_hash_key;
            let scheduler_id = self.scheduler_id;
            let engine = self.engine;
            {
                let mut st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
                if st.worker_idle[wid] {
                    st.worker_idle[wid] = false;
                    st.busy_workers += 1;
                }
            }
            hub.live_remote_workers.fetch_add(1, Ordering::AcqRel);
            match std::thread::Builder::new()
                .name(format!("mo-sched-{wid}"))
                .stack_size(MO_DEFAULT_STACK_SIZE as usize / 2)
                .spawn(move || {
                    run_remote_worker(
                        wid,
                        scheduler_id,
                        engine,
                        h,
                        wh,
                        cur_s,
                        old_s,
                        limits,
                        root_budget,
                        root_hash_key,
                    );
                }) {
                Ok(handle) => handles.push(handle),
                Err(_) => {
                    hub.live_remote_workers.fetch_sub(1, Ordering::AcqRel);
                    let mut st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if !st.worker_idle[wid] {
                        st.worker_idle[wid] = true;
                        st.busy_workers = st.busy_workers.saturating_sub(1);
                    }
                    break;
                }
            }
        }
        let actual_workers = 1 + handles.len();
        hub.active_workers.store(actual_workers, Ordering::Release);
        let mut guard = hub
            .worker_handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.extend(handles);
    }

    pub(super) fn try_reserve_spawn_slot(&self) -> bool {
        match &self.driver {
            ExecDriver::Sim(_) => false,
            ExecDriver::Real { hub } => hub.try_reserve_spawn_slot(),
        }
    }

    pub(super) fn release_spawn_slot(&self) {
        if let ExecDriver::Real { hub } = &self.driver {
            hub.release_spawn_slot();
        }
    }

    pub(super) fn push_spawn_job_reserved(&self, job: SpawnJob) {
        if let ExecDriver::Real { hub } = &self.driver {
            hub.push_spawn_job_reserved(job);
        }
    }

    pub(super) fn submit_io(&self, pid: u64, io_id: u64, work: BlockingIoWork) {
        if let ExecDriver::Real { hub } = &self.driver {
            hub.submit_io(self.worker_id, pid, io_id, work);
        }
    }

    pub(super) fn terminate_process(&mut self, pid: u64, reason: ExitReason) {
        let active_workers = self.driver.active_workers();
        let mut wakes = Vec::new();
        self.driver.with_coord(|st, sim| {
            st.terminate_process(&mut wakes, pid, reason, active_workers, sim);
        });
        self.deliver_wakes(wakes);
    }

    pub(super) fn scan_initial_caps(&mut self) {
        let vals: Vec<Value> = self
            .procs
            .get(&self.active_main_pid)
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

    fn advance_sim_time_to(&mut self, target_us: u64) {
        let delta = if let ExecDriver::Sim(state) = &mut self.driver {
            if target_us > state.sim.virtual_now_us {
                let d = target_us - state.sim.virtual_now_us;
                state.sim.virtual_now_us = target_us;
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
        let applied = if let ExecDriver::Sim(state) = &mut self.driver {
            let prev = state.sim.virtual_now_us;
            state.sim.virtual_now_us = state.sim.virtual_now_us.saturating_add(delta_us);
            state.sim.virtual_now_us - prev
        } else {
            0
        };
        if applied > 0 {
            self.host.advance_fake_clocks(applied);
        }
    }

    fn check_sim_step_budget(&mut self) -> bool {
        let ok = match &mut self.driver {
            ExecDriver::Sim(state) => state.sim.step_budget(),
            ExecDriver::Real { .. } => true,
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

    pub(super) fn set_busy(&mut self) {
        if !self.idle_marked {
            return;
        }
        if let ExecDriver::Real { ref hub } = self.driver {
            if self.worker_id < 64 {
                hub.idle_mask
                    .fetch_and(!(1u64 << self.worker_id), Ordering::SeqCst);
            }
            let mut st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.worker_idle[self.worker_id] {
                st.worker_idle[self.worker_id] = false;
                st.busy_workers += 1;
            }
        }
        self.idle_marked = false;
    }

    fn set_idle_and_check_deadlock(&mut self) -> bool {
        let ExecDriver::Real { ref hub } = self.driver else {
            return false;
        };
        if self.worker_id < 64 {
            hub.idle_mask
                .fetch_or(1u64 << self.worker_id, Ordering::SeqCst);
        }
        let mut st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.idle_marked && !st.worker_idle[self.worker_id] {
            st.worker_idle[self.worker_id] = true;
            st.busy_workers = st.busy_workers.saturating_sub(1);
            self.idle_marked = true;
        }
        let all_idle = st.busy_workers == 0
            && hub.total_timers.load(Ordering::SeqCst) == 0
            && hub.total_in_flight_io.load(Ordering::SeqCst) == 0
            && st.pending_drain.is_none()
            && hub.pending_spawns.load(Ordering::SeqCst) == 0
            && hub.pending_events.load(Ordering::SeqCst) == 0
            && self.fake_http_waiters.is_empty();
        let notify_root = self.worker_id != 0 && all_idle;
        drop(st);
        if notify_root {
            hub.wakes[0].nudge();
        }
        self.worker_id == 0 && all_idle
    }

    fn run_loop(&mut self) -> Option<ControlledOutcome> {
        loop {
            if self.worker_id == 0 {
                if self.rewind_captured.is_some() {
                    return Some(ControlledOutcome::Cancelled);
                }
                if let Some(outcome) = self.root_outcome.take() {
                    return Some(outcome);
                }
                if self.check_cancelled() {
                    return Some(ControlledOutcome::Cancelled);
                }
            } else if let ExecDriver::Real { ref hub } = self.driver
                && hub.shutdown.load(Ordering::Acquire)
            {
                return None;
            }

            self.drain_dropped_mailboxes();

            if self.worker_id == 0
                && self.trace_scheduling
                && let Some(player) = self.host.trace_player()
            {
                if !self.replay_step(&player) {
                    continue;
                }
                if self.rewind_captured.is_some() {
                    return Some(ControlledOutcome::Cancelled);
                }
                if let Some(outcome) = self.root_outcome.take() {
                    return Some(outcome);
                }
                continue;
            }

            self.drain_inbox_events();
            if self.worker_id == 0 {
                self.poll_upgrade_commands();
                self.check_pending_drain();
                self.poll_fake_http_waiters();
            }
            self.fire_due_timers();

            if self.worker_id == 0
                && let Some(outcome) = self.root_outcome.take()
            {
                return Some(outcome);
            }

            if let Some(pid) = self.pop_next_ready() {
                if !self.procs.contains_key(&pid) {
                    continue;
                }
                if !self.check_sim_step_budget() {
                    continue;
                }
                self.set_busy();
                if self.worker_id == 0
                    && self.trace_scheduling
                    && let Some(recorder) = self.host.trace_recorder()
                {
                    recorder.record_process_wake(TRACE_WAKE_STEP, pid);
                }
                self.run_process_slice(pid);
                self.drain_dropped_mailboxes();
                if self.worker_id == 0 {
                    self.poll_fake_http_waiters();
                    self.maybe_verify_invariants();
                }
                continue;
            }

            let stolen = if let ExecDriver::Real { ref hub } = self.driver {
                hub.steal_spawn_job(self.worker_id)
            } else {
                None
            };
            if let Some(job) = stolen {
                self.set_busy();
                self.claim_and_materialize(job);
                continue;
            }

            if self.worker_id == 0 {
                if !self.procs.contains_key(&self.active_main_pid) {
                    return Some(
                        self.root_outcome
                            .take()
                            .unwrap_or(ControlledOutcome::Returned(Value::Unit)),
                    );
                }
                if self.check_cancelled() {
                    return Some(ControlledOutcome::Cancelled);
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
                    return Some(self.root_deadlock_defect());
                }
            } else if let ExecDriver::Real { ref hub } = self.driver
                && hub.shutdown.load(Ordering::Acquire)
            {
                return None;
            }

            if self.set_idle_and_check_deadlock() {
                return Some(self.root_deadlock_defect());
            }

            if let ExecDriver::Real { ref hub } = self.driver {
                if hub.pending_spawns.load(Ordering::SeqCst) > 0 {
                    self.set_busy();
                    continue;
                }
                if self.worker_id != 0 && hub.shutdown.load(Ordering::SeqCst) {
                    return None;
                }
                let now = hub.now_us();
                let next_timer_wait = self
                    .timers
                    .keys()
                    .next()
                    .map(|&(deadline, _)| Duration::from_micros(deadline.saturating_sub(now)));
                let drain_wait = if self.worker_id == 0 {
                    let st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
                    st.pending_drain
                        .as_ref()
                        .map(|d| d.deadline.saturating_duration_since(Instant::now()))
                } else {
                    None
                };
                let combined_wait = match (next_timer_wait, drain_wait) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                let wait_dur = if self.worker_id == 0 && self.keep_running.is_some() {
                    let cap = Duration::from_millis(REAL_CANCEL_POLL_MS);
                    Some(combined_wait.map_or(cap, |d| d.min(cap)))
                } else {
                    combined_wait
                };
                hub.wakes[self.worker_id].wait(wait_dur);
                self.set_busy();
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
                self.driver.dec_timer_count();
                self.fire_timer_event(timer_id, event);
            }
            if self.root_outcome.is_some() {
                return true;
            }
        }
        self.poll_fake_http_waiters();
        if !self.procs.contains_key(&self.active_main_pid) {
            return true;
        }
        let pid = match player.consume_process_wake(TRACE_WAKE_STEP) {
            Ok(pid) => pid,
            Err(err) => {
                self.handle_host_error(0, err);
                return true;
            }
        };
        let Some(pos) = self.ready.iter().position(|&p| p == pid) else {
            self.handle_host_error(
                0,
                mo_host::HostError::Bug {
                    reason: "trace replay diverged from recorded host operation",
                    detail: Some(format!("recorded process p{pid} is not runnable")),
                },
            );
            return true;
        };
        self.ready.remove(pos);
        if !self.procs.contains_key(&pid) {
            return false;
        }
        self.run_process_slice(pid);
        self.drain_dropped_mailboxes();
        self.poll_fake_http_waiters();
        true
    }

    pub(super) fn drain_children(&mut self, timeout: Duration) {
        if let ExecDriver::Real { ref hub } = self.driver {
            hub.wake_io_reactor();
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let live = self.driver.read_coord(|st| st.live_children);
            if live == 0 {
                break;
            }
            self.drain_dropped_mailboxes();
            self.drain_inbox_events();
            if self.worker_id == 0 {
                self.poll_fake_http_waiters();
            }
            self.fire_due_timers();
            if let Some(pid) = self.pop_next_ready() {
                if pid != self.active_main_pid && self.procs.contains_key(&pid) {
                    self.run_process_slice(pid);
                    self.drain_dropped_mailboxes();
                }
                continue;
            }
            let stolen = if let ExecDriver::Real { ref hub } = self.driver {
                hub.steal_spawn_job(self.worker_id)
            } else {
                None
            };
            if let Some(job) = stolen {
                self.claim_and_materialize(job);
                continue;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            match &self.driver {
                ExecDriver::Sim(_) => break,
                ExecDriver::Real { hub } => {
                    if hub.active_worker_count() == 1
                        && self.timers.is_empty()
                        && hub.total_in_flight_io.load(Ordering::SeqCst) == 0
                        && hub.pending_events.load(Ordering::SeqCst) == 0
                    {
                        break;
                    }
                    let wait_cap = remaining.min(Duration::from_millis(REAL_CANCEL_POLL_MS));
                    hub.wakes[self.worker_id].wait(Some(wait_cap));
                }
            }
        }
    }

    pub(super) fn shutdown_local_procs(&mut self) {
        let procs = std::mem::take(&mut self.procs);
        for (pid, mut proc) in procs {
            self.cancel_local_wait(pid, &mut proc.state);
            drop(proc);
        }
        self.drain_dropped_mailboxes();
    }

    pub(super) fn shutdown_all(&mut self) {
        if let ExecDriver::Real { ref hub } = self.driver {
            hub.join_workers();
        }
        let active_main = self.active_main_pid;
        if let Some(root) = self.procs.get(&active_main)
            && let LocalProcState::Waiting(
                LocalWait::HostIo { cancel, .. }
                | LocalWait::HttpAccept { cancel, .. }
                | LocalWait::SimCall { cancel, .. },
            ) = &root.state
        {
            cancel.store(true, Ordering::Release);
        }
        let mut child_pids: Vec<u64> = self.driver.read_coord(|st| {
            st.procs
                .keys()
                .copied()
                .filter(|&pid| pid != active_main)
                .collect()
        });
        child_pids.sort_unstable();
        for &pid in &child_pids {
            if let Some(proc) = self.procs.get(&pid)
                && let LocalProcState::Waiting(
                    LocalWait::HostIo { cancel, .. }
                    | LocalWait::HttpAccept { cancel, .. }
                    | LocalWait::SimCall { cancel, .. },
                ) = &proc.state
            {
                cancel.store(true, Ordering::Release);
            }
        }
        if let ExecDriver::Real { ref hub } = self.driver {
            hub.wake_io_reactor();
        }
        for pid in child_pids {
            let exists = self.driver.read_coord(|st| st.procs.contains_key(&pid));
            if exists {
                self.terminate_process(pid, ExitReason::Killed);
            }
        }
        let root_mboxes: Vec<u64> = self.driver.read_coord(|st| {
            st.procs
                .get(&active_main)
                .map(|p| p.owned_mailboxes.clone())
                .unwrap_or_default()
        });
        for mbox_id in root_mboxes {
            self.close_mailbox(mbox_id);
        }
        self.shutdown_local_procs();
        let scheduler_id = self.scheduler_id;
        self.driver.with_coord(|st, _| {
            st.reset_bound_caps(scheduler_id);
        });
    }

    fn root_deadlock_defect(&self) -> ControlledOutcome {
        ControlledOutcome::Stopped(self.build_proc_defect(
            self.active_main_pid,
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
        if self.ready.is_empty() {
            return None;
        }
        if let ExecDriver::Sim(state) = &mut self.driver {
            let sim = &mut state.sim;
            let idx = sim.pick_index(self.ready.len());
            let chosen_idx = if idx != 0 {
                let target = self.ready[idx];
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
            self.ready.remove(chosen_idx)
        } else {
            self.ready.pop_front()
        }
    }

    fn signal_work_exhausted(&mut self, pid: u64) {
        if self.worker_id == 0 {
            let defect = self.build_proc_defect(
                pid,
                "out of work: instruction budget exhausted".to_string(),
                None,
                0,
                None,
            );
            self.root_outcome = Some(ControlledOutcome::Stopped(defect));
        } else if let ExecDriver::Real { ref hub } = self.driver {
            hub.deliver_remote_wakes(vec![(0, WorkerEvent::WorkExhausted)]);
        }
    }

    fn run_process_slice(&mut self, pid: u64) {
        let completing = match self.procs.get(&pid) {
            Some(p) => match p.state {
                LocalProcState::Runnable => None,
                LocalProcState::CompletingReceive {
                    mailbox_id,
                    want_signals,
                    dest_reg,
                    result_ty,
                    next_pc,
                } => Some((mailbox_id, want_signals, dest_reg, result_ty, next_pc)),
                LocalProcState::Waiting(_) => return,
            },
            None => return,
        };
        if let Some((mailbox_id, want_signals, dest_reg, result_ty, next_pc)) = completing {
            if let Some(p) = self.procs.get_mut(&pid) {
                p.state = LocalProcState::Runnable;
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

        if pid != 0 && self.driver.is_simulated() {
            let mut wakes = Vec::new();
            self.driver.with_coord(|st, sim| {
                let Some(sim) = sim else {
                    return;
                };
                if sim.config.code_swap_rate_pct == 0 || sim.code_swap_sent.contains(&pid) {
                    return;
                }
                let Some(mboxes) = st.procs.get(&pid).map(|p| p.owned_mailboxes.clone()) else {
                    return;
                };
                if (sim.next_u64() % 100) < u64::from(sim.config.code_swap_rate_pct)
                    && sim
                        .try_inject_fault(|| format!("code_swap(p{pid})"))
                        .is_some()
                {
                    sim.log(format!("code_swap p{pid}"));
                    sim.code_swap_sent.insert(pid);
                    for mbox_id in mboxes {
                        let _ = st.try_enqueue_signal(&mut wakes, mbox_id, SignalKind::CodeSwap);
                    }
                }
            });
            self.deliver_wakes(wakes);
        }

        let active_workers = self.driver.active_workers();
        let (live_children, total_procs) = self
            .driver
            .read_coord(|st| (st.live_children, st.procs.len()));
        let is_concurrent = live_children > 0
            || total_procs > 1
            || self.driver.is_simulated()
            || active_workers > 1;
        let reductions = if !is_concurrent {
            None
        } else if let ExecDriver::Sim(state) = &mut self.driver {
            let sim = &mut state.sim;
            if sim.config.enable_jitter && live_children > 0 {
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
        let is_simulated = self.driver.is_simulated();
        let offload_io =
            (live_children > 0 || total_procs > 1 || active_workers > 1) && !is_simulated;
        let offload_sim = !is_simulated;

        let (slice_work, held_real_work) = match &mut self.driver {
            ExecDriver::Sim(state) => (state.work_remaining, false),
            ExecDriver::Real { hub } => {
                let cap = reductions.unwrap_or(u64::MAX);
                match hub.reserve_work_slice(cap) {
                    WorkSliceReserve::Unlimited => (None, false),
                    WorkSliceReserve::Budget(take) => (Some(take), true),
                    WorkSliceReserve::WaitForRefund => {
                        self.ready.push_back(pid);
                        std::thread::yield_now();
                        return;
                    }
                    WorkSliceReserve::Exhausted => {
                        self.signal_work_exhausted(pid);
                        return;
                    }
                }
            }
        };

        let Some(mut proc) = self.procs.remove(&pid) else {
            if held_real_work && let ExecDriver::Real { ref hub } = self.driver {
                let _ = hub.finish_work_slice(slice_work.unwrap_or(0));
            }
            return;
        };

        let pause_at_step = self.rewind_target.as_ref().map(|r| r.step);
        let inspect_target = self.rewind_target.as_ref().and_then(|r| r.inspect.clone());
        let initial_steps = if pause_at_step.is_some() {
            self.driver.total_steps()
        } else {
            0
        };

        let (step_outcome, executed, work_left, captured) = {
            let img = self.code_server.image_for(proc.generation);
            let observer = if self.worker_id == 0 && pid == self.active_main_pid {
                self.observer.as_deref_mut()
            } else {
                None
            };
            let mut ctx = ExecCtx {
                #[cfg(feature = "jit")]
                native: if is_simulated {
                    None
                } else {
                    img.native_for(self.engine)
                },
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
                work_remaining: slice_work,
                reductions_left: reductions,
                can_suspend: true,
                offload_blocking_io: offload_io,
                offload_sim_calls: offload_sim,
                keep_running: if self.worker_id == 0 {
                    self.keep_running.as_deref_mut()
                } else {
                    None
                },
                trace: if self.worker_id == 0 {
                    img.trace.as_ref()
                } else {
                    None
                },
                observer,
                pause_at_step,
                steps_done: initial_steps,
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
            let delta = ctx.steps_done.saturating_sub(initial_steps);
            (outcome, delta, ctx.work_remaining, rew)
        };
        self.driver.add_steps(executed);
        let work_exhausted = match &mut self.driver {
            ExecDriver::Sim(state) => {
                state.work_remaining = work_left;
                work_left == Some(0)
            }
            ExecDriver::Real { hub } => {
                if held_real_work {
                    hub.finish_work_slice(work_left.unwrap_or(0))
                } else {
                    false
                }
            }
        };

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
                    self.ready.push_back(pid);
                }
            }
            StepOutcome::ProcessOp(req) => {
                self.handle_process_op(pid, req);
            }
            StepOutcome::ClockSleep(req) => {
                self.handle_clock_sleep(pid, req);
            }
            StepOutcome::BlockingIo(suspend) => {
                self.handle_blocking_io(pid, suspend);
            }
            StepOutcome::SimCall(suspend) => {
                self.handle_sim_call(pid, suspend);
            }
            StepOutcome::Done(outcome) => {
                self.handle_process_done(pid, outcome, work_exhausted);
            }
        }
    }

    fn handle_process_done(&mut self, pid: u64, outcome: ControlledOutcome, work_exhausted: bool) {
        if matches!(outcome, ControlledOutcome::Cancelled) {
            if work_exhausted {
                self.signal_work_exhausted(pid);
                return;
            }
            if self.worker_id == 0 && self.check_cancelled() {
                self.root_outcome = Some(ControlledOutcome::Cancelled);
                return;
            }
            if let ExecDriver::Real { ref hub } = self.driver
                && hub.has_work_limit
            {
                if self.procs.contains_key(&pid) {
                    self.ready.push_back(pid);
                }
                return;
            }
        }
        if self.worker_id == 0 && pid == self.active_main_pid {
            self.root_outcome = Some(outcome);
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
            ControlledOutcome::Cancelled => ExitReason::WorkLimit,
        };
        self.terminate_process(pid, reason);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "remote worker bootstrap binds worker id, hub, shared code generations, limits, and hash key"
)]
fn run_remote_worker(
    worker_id: usize,
    scheduler_id: u64,
    engine: Engine,
    hub: Arc<RealHub>,
    wh: Arc<WorkerHost>,
    cur_s: Arc<SharedCodeGen>,
    old_s: Option<Arc<SharedCodeGen>>,
    limits: Limits,
    root_budget: HeapBudget,
    root_hash_key: [u64; 2],
) {
    let finish_worker = |h: &RealHub, already_idle: bool| {
        if !already_idle {
            let mut st = h.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !st.worker_idle[worker_id] {
                st.worker_idle[worker_id] = true;
                st.busy_workers = st.busy_workers.saturating_sub(1);
            }
        }
        h.live_remote_workers.fetch_sub(1, Ordering::AcqRel);
        h.purge_sync.notify_worker_exit();
    };

    let init_budget_for = |gen_id: u64| -> (Limits, Option<u64>) {
        if gen_id > 0 {
            (
                Limits {
                    heap_size: limits
                        .heap_size
                        .min(mo_def::limits::MO_LIMIT_UPGRADE_RESTART_HEAP as usize),
                    ..limits
                },
                Some(mo_def::limits::MO_LIMIT_UPGRADE_RESTART_WORK),
            )
        } else {
            (limits, None)
        }
    };
    let (cur_limits, cur_budget) = init_budget_for(cur_s.id);
    let Ok(cur_img) = Image::init_worker(
        cur_s.file.clone(),
        Arc::clone(&cur_s.decoded),
        cur_limits,
        cur_budget,
    ) else {
        finish_worker(&hub, false);
        return;
    };
    let cur_gen = CodeGeneration::from_shared(&cur_s, cur_img);
    drop(cur_s);
    let old_gen = old_s.and_then(|os| {
        let (old_limits, old_budget) = init_budget_for(os.id);
        Image::init_worker(
            os.file.clone(),
            Arc::clone(&os.decoded),
            old_limits,
            old_budget,
        )
        .ok()
        .map(|img| CodeGeneration::from_shared(&os, img))
    });
    let worker_cs = CodeServer::from_generations(cur_gen, old_gen);
    let Ok(mut worker_host_ctx) = wh.start(Arc::clone(&hub.cancel)) else {
        finish_worker(&hub, false);
        return;
    };
    let hub_for_cleanup = Arc::clone(&hub);
    let mut rt = WorkerRuntime {
        worker_id,
        scheduler_id,
        engine,
        code_server: worker_cs,
        upgrade_rx: None,
        host: &mut worker_host_ctx,
        root_limits: limits,
        root_budget,
        root_hash_key,
        keep_running: None,
        observer: None,
        driver: ExecDriver::new_real(hub),
        forced_sim: false,
        trace_scheduling: false,
        procs: HashMap::new(),
        active_main_pid: 0,
        ready: VecDeque::new(),
        dropped_mailboxes: Rc::new(RefCell::new(Vec::new())),
        timers: BTreeMap::new(),
        timer_deadlines: HashMap::new(),
        fake_http_waiters: Vec::new(),
        root_outcome: None,
        rewind_target: None,
        rewind_captured: None,
        idle_marked: false,
    };
    let _ = rt.run_loop();
    rt.shutdown_local_procs();
    let idle_marked = rt.idle_marked;
    drop(rt);
    finish_worker(&hub_for_cleanup, idle_marked);
}

#[expect(
    clippy::expect_used,
    reason = "process completing a host operation always has an active call frame"
)]
pub(super) fn complete_host_op(
    file: &BytecodeFile,
    proc: &mut LocalProc<'_>,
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
