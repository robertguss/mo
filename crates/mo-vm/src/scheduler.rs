use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use mo_bytecode::types::TypeTable;
use mo_bytecode::{BytecodeFile, Capability};
use mo_def::HostOpId;
use mo_def::limits::{
    MO_LIMIT_PROCESS_IO_WORKERS, MO_LIMIT_PROCESS_MAX_CHILDREN, MO_LIMIT_PROCESS_MAX_LINKS,
    MO_LIMIT_PROCESS_MAX_MAILBOX, MO_LIMIT_PROCESS_MAX_MAILBOXES, MO_LIMIT_PROCESS_MAX_MONITORS,
    MO_LIMIT_PROCESS_MAX_MSG_BYTES, MO_LIMIT_PROCESS_REDUCTIONS,
};
use mo_heap::saved::{SavedError, decode_message, encode_message};
use mo_heap::{Heap, HeapError, MailboxHandle, ProcessPid, Value};
use mo_host::{
    BlockingIoDone, HostContext, HostError, IoPool, PendingBlockingIo, clock_advance_fake,
    clock_advance_fake_to, clock_fake_now, finish_blocking_io,
};

use crate::spawn_seed::{SpawnSeedError, WorkerClosureSeed};
use crate::{
    CallObserver, ControlledOutcome, Defect, ExecCtx, Globals, Image, Limits, RegState, VmStack,
    frame_size_bytes, host_error_to_defect, oom_defect,
};

static NEXT_SCHEDULER_ID: AtomicU64 = AtomicU64::new(1);

const MAX_EXIT_HISTORY: usize = 8192;
const MAX_SIM_TRACE_EVENTS: usize = 4096;
const SIM_PREEMPT_TICK_US: u64 = 100;
const SIM_JITTER_MIN_REDUCTIONS: u64 = 16;
const SIM_JITTER_SPAN_REDUCTIONS: u64 = 241;
const REAL_CANCEL_POLL_MS: u64 = 5;

const SEND_ERR_FULL: u32 = 0;
const SEND_ERR_DEAD: u32 = 1;
const SEND_ERR_TOO_LARGE: u32 = 2;

const RECV_ERR_TIMED_OUT: u32 = 0;
const RECV_ERR_CLOSED: u32 = 1;

const SPAWN_ERR_TOO_MANY_CHILDREN: u32 = 0;
const SPAWN_ERR_TOO_MANY_MAILBOXES: u32 = 1;
const SPAWN_ERR_INVALID_OPTIONS: u32 = 2;
const SPAWN_ERR_SHUTDOWN: u32 = 3;

const PROC_ERR_TOO_MANY_MONITORS: u32 = 0;
const PROC_ERR_TOO_MANY_LINKS: u32 = 1;
const PROC_ERR_INVALID_TIMEOUT: u32 = 2;
const PROC_ERR_NOT_ALIVE: u32 = 3;
const PROC_ERR_NOT_OWNER: u32 = 4;

const EXIT_TAG_NORMAL: u32 = 0;
const EXIT_TAG_STOPPED: u32 = 1;
const EXIT_TAG_OOM: u32 = 2;
const EXIT_TAG_WORK_LIMIT: u32 = 3;
const EXIT_TAG_KILLED: u32 = 4;
const EXIT_TAG_SIMULATED_CRASH: u32 = 5;

const INBOX_TAG_MESSAGE: u32 = 0;
const INBOX_TAG_DOWN: u32 = 1;
const INBOX_TAG_EXIT: u32 = 2;

pub(crate) struct ChildBudget {
    limit: u32,
    used: Cell<u32>,
    parent: Option<Rc<ChildBudget>>,
}

impl ChildBudget {
    fn root() -> Rc<Self> {
        Rc::new(Self {
            limit: MO_LIMIT_PROCESS_MAX_CHILDREN as u32,
            used: Cell::new(0),
            parent: None,
        })
    }

    fn narrow(self: &Rc<Self>, limit: u32) -> Rc<Self> {
        Rc::new(Self {
            limit,
            used: Cell::new(0),
            parent: Some(Rc::clone(self)),
        })
    }

    fn can_reserve(&self) -> bool {
        let mut cursor = Some(self);
        while let Some(node) = cursor {
            if node.used.get() >= node.limit {
                return false;
            }
            cursor = node.parent.as_deref();
        }
        true
    }

    fn reserve(&self) {
        let mut cursor = Some(self);
        while let Some(node) = cursor {
            node.used.set(node.used.get() + 1);
            cursor = node.parent.as_deref();
        }
    }

    fn release(&self) {
        let mut cursor = Some(self);
        while let Some(node) = cursor {
            node.used.set(node.used.get().saturating_sub(1));
            cursor = node.parent.as_deref();
        }
    }
}

pub(crate) struct ProcessesCap {
    pub(crate) scheduler_id: Cell<u64>,
    pub(crate) simulated_seed: Option<u64>,
    pub(crate) budget: Rc<ChildBudget>,
}

pub(crate) fn make_real_processes_capability(heap: &Heap, ty: u32) -> Result<Value, HeapError> {
    heap.alloc_capability(
        Capability::Processes,
        ty,
        Rc::new(ProcessesCap {
            scheduler_id: Cell::new(0),
            simulated_seed: None,
            budget: ChildBudget::root(),
        }),
    )
}

pub fn make_simulated_processes_capability(
    heap: &Heap,
    ty: u32,
    seed: u64,
) -> Result<Value, HeapError> {
    heap.alloc_capability(
        Capability::Processes,
        ty,
        Rc::new(ProcessesCap {
            scheduler_id: Cell::new(0),
            simulated_seed: Some(seed),
            budget: ChildBudget::root(),
        }),
    )
}

pub(crate) fn is_process_host_op(op: HostOpId) -> bool {
    matches!(
        op,
        HostOpId::ProcessesSpawn
            | HostOpId::ProcessesSpawnLinked
            | HostOpId::ProcessesOpenMailbox
            | HostOpId::ProcessesMaxChildren
            | HostOpId::ProcessesMonitor
            | HostOpId::ProcessesDemonitor
            | HostOpId::ProcessesLink
            | HostOpId::ProcessesUnlink
            | HostOpId::ProcessesStop
            | HostOpId::ProcessesSelfId
            | HostOpId::ProcessesAlive
            | HostOpId::ProcessesSimulated
            | HostOpId::PidSend
            | HostOpId::PidSendWait
            | HostOpId::PidAlive
            | HostOpId::PidId
            | HostOpId::MailboxReceive
            | HostOpId::MailboxReceiveSignal
            | HostOpId::MailboxTrapExits
            | HostOpId::MailboxLen
            | HostOpId::MailboxClose
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExitReason {
    Normal,
    Stopped(String),
    OutOfMemory,
    WorkLimit,
    Killed,
    SimulatedCrash,
}

impl ExitReason {
    fn describe(&self) -> String {
        match self {
            Self::Normal => "normal".to_string(),
            Self::Stopped(msg) => format!("stopped: {msg}"),
            Self::OutOfMemory => "out of memory".to_string(),
            Self::WorkLimit => "work limit".to_string(),
            Self::Killed => "killed".to_string(),
            Self::SimulatedCrash => "simulated crash".to_string(),
        }
    }
}

pub(crate) struct ProcessOpRequest {
    pub(crate) op: HostOpId,
    pub(crate) dest_reg: u32,
    pub(crate) result_ty: u32,
    pub(crate) next_pc: u32,
    pub(crate) args: Vec<Value>,
    pub(crate) arg_types: Vec<u32>,
}

pub(crate) struct ClockSleepRequest {
    pub(crate) clock_val: Value,
    pub(crate) is_fake: bool,
    pub(crate) duration_us: i64,
    pub(crate) dest_reg: u32,
    pub(crate) next_pc: u32,
}

pub(crate) struct BlockingIoSuspend {
    pub(crate) pending: PendingBlockingIo,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) dest_reg: u32,
    pub(crate) next_pc: u32,
}

pub(crate) enum StepOutcome {
    Done(ControlledOutcome),
    Yielded,
    ProcessOp(ProcessOpRequest),
    ClockSleep(ClockSleepRequest),
    BlockingIo(BlockingIoSuspend),
}

struct IoCompletion {
    pid: u64,
    io_id: u64,
    done: BlockingIoDone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimConfig {
    pub seed: u64,
    pub enable_jitter: bool,
    pub enable_reorder: bool,
    pub enable_timer_storms: bool,
    pub duplicate_rate_pct: u8,
    pub crash_rate_pct: u8,
    pub crash_unsupervised: bool,
    pub active_faults: Option<BTreeSet<usize>>,
    pub record_trace: bool,
    pub verify_invariants: bool,
}

impl SimConfig {
    #[must_use]
    pub fn basic(seed: u64) -> Self {
        Self {
            seed,
            enable_jitter: false,
            enable_reorder: false,
            enable_timer_storms: false,
            duplicate_rate_pct: 0,
            crash_rate_pct: 0,
            crash_unsupervised: false,
            active_faults: None,
            record_trace: false,
            verify_invariants: false,
        }
    }

    #[must_use]
    pub fn vopr(seed: u64) -> Self {
        Self {
            seed,
            enable_jitter: true,
            enable_reorder: true,
            enable_timer_storms: true,
            duplicate_rate_pct: 0,
            crash_rate_pct: 0,
            crash_unsupervised: false,
            active_faults: None,
            record_trace: true,
            verify_invariants: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimFaultEvent {
    pub index: usize,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimTraceEvent {
    pub tick_us: u64,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimReport {
    pub seed: u64,
    pub trace: Vec<SimTraceEvent>,
    pub faults: Vec<SimFaultEvent>,
}

impl SimReport {
    #[must_use]
    pub fn render_trace(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(&mut out, "seed={}", self.seed);
        for ev in &self.trace {
            let _ = writeln!(&mut out, "t={}us {}", ev.tick_us, ev.detail);
        }
        out
    }

    #[must_use]
    pub fn short_trace(&self, max_events: usize) -> String {
        let take = self.trace.len().min(max_events);
        let start = self.trace.len().saturating_sub(take);
        self.trace[start..]
            .iter()
            .map(|ev| format!("t={}us:{}", ev.tick_us, ev.detail))
            .collect::<Vec<_>>()
            .join(" -> ")
    }
}

pub(crate) struct SimDriver {
    config: SimConfig,
    rng_state: u64,
    virtual_now_us: u64,
    next_fault_index: usize,
    trace: Vec<SimTraceEvent>,
    faults: Vec<SimFaultEvent>,
}

impl SimDriver {
    pub(crate) fn new(seed: u64) -> Self {
        Self::with_config(SimConfig::basic(seed))
    }

    pub(crate) fn with_config(config: SimConfig) -> Self {
        Self {
            rng_state: config.seed,
            config,
            virtual_now_us: 0,
            next_fault_index: 0,
            trace: Vec::new(),
            faults: Vec::new(),
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.rng_state = self.rng_state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.rng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn pick_index(&mut self, len: usize) -> usize {
        if len <= 1 {
            return 0;
        }
        (self.next_u64() % (len as u64)) as usize
    }

    fn try_inject_fault(&mut self, kind: impl FnOnce() -> String) -> Option<usize> {
        let index = self.next_fault_index;
        self.next_fault_index += 1;
        let enabled = self
            .config
            .active_faults
            .as_ref()
            .is_none_or(|set| set.contains(&index));
        if enabled {
            if self.config.record_trace {
                self.faults.push(SimFaultEvent {
                    index,
                    kind: kind(),
                });
            }
            Some(index)
        } else {
            None
        }
    }

    fn log(&mut self, detail: String) {
        if self.config.record_trace && self.trace.len() < MAX_SIM_TRACE_EVENTS {
            self.trace.push(SimTraceEvent {
                tick_us: self.virtual_now_us,
                detail,
            });
        }
    }

    fn into_report(self) -> SimReport {
        SimReport {
            seed: self.config.seed,
            trace: self.trace,
            faults: self.faults,
        }
    }
}

enum SchedulerDriver {
    Real {
        start: Instant,
        pool: Option<IoPool>,
        tx: Option<mpsc::Sender<IoCompletion>>,
        rx: Option<mpsc::Receiver<IoCompletion>>,
        in_flight: usize,
    },
    Simulated(SimDriver),
}

impl SchedulerDriver {
    fn new_real() -> Self {
        Self::Real {
            start: Instant::now(),
            pool: None,
            tx: None,
            rx: None,
            in_flight: 0,
        }
    }

    fn now_us(&self) -> u64 {
        match self {
            Self::Real { start, .. } => {
                u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
            }
            Self::Simulated(sim) => sim.virtual_now_us,
        }
    }

    fn is_simulated(&self) -> bool {
        matches!(self, Self::Simulated(_))
    }

    fn in_flight_io(&self) -> usize {
        match self {
            Self::Real { in_flight, .. } => *in_flight,
            Self::Simulated(_) => 0,
        }
    }

    fn submit_io(&mut self, pid: u64, io_id: u64, work: mo_host::BlockingIoWork) {
        let Self::Real {
            pool,
            tx,
            rx,
            in_flight,
            ..
        } = self
        else {
            unreachable!("submit_io only called in Real mode");
        };
        if pool.is_none() {
            let (sender, receiver) = mpsc::channel();
            *pool = Some(IoPool::new(MO_LIMIT_PROCESS_IO_WORKERS as usize));
            *tx = Some(sender);
            *rx = Some(receiver);
        }
        let Some(sender) = tx.as_ref().cloned() else {
            return;
        };
        let Some(io_pool) = pool.as_mut() else {
            return;
        };
        *in_flight += 1;
        if let Err(fallback) = io_pool.submit(move || {
            let done = work.execute();
            let _ = sender.send(IoCompletion { pid, io_id, done });
        }) {
            fallback();
        }
    }
}

enum SignalKind {
    Down {
        monitor_id: u64,
        target_pid: u64,
        reason: ExitReason,
    },
    Exit {
        from_pid: u64,
        reason: ExitReason,
    },
}

enum MailboxEntry {
    Data { sender: u64, bytes: Vec<u8> },
    Signal(SignalKind),
}

impl MailboxEntry {
    fn origin_pid(&self) -> u64 {
        match self {
            Self::Data { sender, .. } => *sender,
            Self::Signal(SignalKind::Down { target_pid, .. }) => *target_pid,
            Self::Signal(SignalKind::Exit { from_pid, .. }) => *from_pid,
        }
    }
}

struct SendWaiter {
    waiter_id: u64,
    sender_pid: u64,
    bytes: Vec<u8>,
    dest_reg: u32,
    result_ty: u32,
    next_pc: u32,
    timer_id: u64,
}

struct RecvWaiter {
    want_signals: bool,
    dest_reg: u32,
    result_ty: u32,
    next_pc: u32,
    timer_id: u64,
}

struct MailboxSlot {
    owner_pid: u64,
    capacity: usize,
    queue: VecDeque<MailboxEntry>,
    data_count: usize,
    closed: Rc<Cell<bool>>,
    send_waiters: VecDeque<SendWaiter>,
    recv_waiter: Option<RecvWaiter>,
    attached_monitors: BTreeSet<u64>,
}

struct MonitorEntry {
    watcher_pid: u64,
    dest_mailbox_id: u64,
    target_pid: u64,
}

struct StopWaiter {
    caller_pid: u64,
    dest_reg: u32,
    result_ty: u32,
    next_pc: u32,
    timer_id: u64,
}

enum TimerEvent {
    ReceiveTimeout {
        pid: u64,
        mailbox_id: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
    },
    SendWaitTimeout {
        pid: u64,
        mailbox_id: u64,
        waiter_id: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
    },
    SleepWake {
        pid: u64,
        clock_val: Option<Value>,
        target_fake_time_us: Option<i64>,
        dest_reg: u32,
        next_pc: u32,
    },
    StopEscalation {
        target_pid: u64,
    },
}

enum WaitState {
    Receive {
        mailbox_id: u64,
        timer_id: u64,
    },
    SendWait {
        mailbox_id: u64,
        waiter_id: u64,
        timer_id: u64,
    },
    Sleep {
        timer_id: u64,
    },
    Stopping {
        target_pid: u64,
        timer_id: u64,
    },
    HostIo {
        io_id: u64,
        pending: PendingBlockingIo,
        cancel: Arc<AtomicBool>,
        dest_reg: u32,
        next_pc: u32,
    },
}

enum ProcState {
    Runnable,
    CompletingReceive {
        mailbox_id: u64,
        want_signals: bool,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
    },
    Waiting(WaitState),
}

enum ProcHeap<'a> {
    Borrowed(&'a Heap),
    Owned(Heap),
}

impl ProcHeap<'_> {
    fn as_heap(&self) -> &Heap {
        match self {
            Self::Borrowed(h) => h,
            Self::Owned(h) => h,
        }
    }
}

struct ProcessVm<'a> {
    heap: ProcHeap<'a>,
    limits: Limits,
    stack: VmStack,
    stack_bytes: usize,
    state: ProcState,
    owned_mailboxes: Vec<u64>,
    trap_exits_mailbox: Option<u64>,
    links: BTreeSet<u64>,
    outgoing_monitors: BTreeSet<u64>,
    incoming_monitors: BTreeSet<u64>,
    stop_waiters: Vec<StopWaiter>,
    budget: Option<Rc<ChildBudget>>,
}

struct Scheduler<'a, 'k, 'f> {
    scheduler_id: u64,
    image: &'a Image,
    host: &'a mut HostContext,
    root_limits: Limits,
    root_hash_key: [u64; 2],
    work_remaining: Option<u64>,
    keep_running: Option<&'k mut (dyn FnMut() -> bool + 'f)>,
    observer: Option<&'a mut CallObserver>,
    total_steps: u64,
    driver: SchedulerDriver,
    forced_sim: bool,
    procs: HashMap<u64, ProcessVm<'a>>,
    live_children: usize,
    ready_queue: VecDeque<u64>,
    mailboxes: HashMap<u64, MailboxSlot>,
    dropped_mailboxes: Rc<RefCell<Vec<u64>>>,
    monitors: HashMap<u64, MonitorEntry>,
    timers: BTreeMap<(u64, u64), TimerEvent>,
    timer_deadlines: HashMap<u64, u64>,
    last_exit_reasons: HashMap<u64, ExitReason>,
    exit_history_order: VecDeque<u64>,
    next_pid: u64,
    next_mailbox_id: u64,
    next_monitor_id: u64,
    next_timer_id: u64,
    next_waiter_id: u64,
    next_io_id: u64,
    root_outcome: Option<ControlledOutcome>,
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
}

pub(crate) fn run_root(
    req: RunRootRequest<'_, '_, '_>,
) -> (ControlledOutcome, u64, Option<SimReport>) {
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
    } = req;
    let scheduler_id = NEXT_SCHEDULER_ID.fetch_add(1, Ordering::Relaxed);
    let root_hash_key = root_heap.hash_key();
    let mut procs = HashMap::new();
    procs.insert(
        0,
        ProcessVm {
            heap: ProcHeap::Borrowed(root_heap),
            limits,
            stack,
            stack_bytes,
            state: ProcState::Runnable,
            owned_mailboxes: Vec::new(),
            trap_exits_mailbox: None,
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

    let mut sched = Scheduler {
        scheduler_id,
        image,
        host,
        root_limits: limits,
        root_hash_key,
        work_remaining,
        keep_running,
        observer,
        total_steps: 0,
        driver,
        forced_sim,
        procs,
        live_children: 0,
        ready_queue,
        mailboxes: HashMap::new(),
        dropped_mailboxes: Rc::new(RefCell::new(Vec::new())),
        monitors: HashMap::new(),
        timers: BTreeMap::new(),
        timer_deadlines: HashMap::new(),
        last_exit_reasons: HashMap::new(),
        exit_history_order: VecDeque::new(),
        next_pid: 1,
        next_mailbox_id: 1,
        next_monitor_id: 1,
        next_timer_id: 1,
        next_waiter_id: 1,
        next_io_id: 1,
        root_outcome: None,
    };

    let outcome = sched.run_loop();
    sched.shutdown_children();
    let total_steps = sched.total_steps;
    let report = match sched.driver {
        SchedulerDriver::Simulated(sim) if sim.config.record_trace => Some(sim.into_report()),
        _ => None,
    };
    (outcome, total_steps, report)
}

impl<'a> Scheduler<'a, '_, '_> {
    fn run_loop(&mut self) -> ControlledOutcome {
        loop {
            if let Some(outcome) = self.root_outcome.take() {
                return outcome;
            }
            self.drain_dropped_mailboxes();
            self.drain_io_completions();
            self.fire_due_timers();
            if let Some(outcome) = self.root_outcome.take() {
                return outcome;
            }

            if let Some(pid) = self.pop_next_ready() {
                if !self.procs.contains_key(&pid) {
                    continue;
                }
                self.run_process_slice(pid);
                self.drain_dropped_mailboxes();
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
                    if let SchedulerDriver::Simulated(sim) = &mut self.driver
                        && deadline > sim.virtual_now_us
                    {
                        sim.virtual_now_us = deadline;
                    }
                    self.fire_due_timers();
                    continue;
                }
                return self.root_deadlock_defect();
            }

            if self.timers.is_empty() && self.driver.in_flight_io() == 0 {
                return self.root_deadlock_defect();
            }
            self.wait_real_event();
        }
    }

    fn shutdown_children(&mut self) {
        let mut child_pids: Vec<u64> = self.procs.keys().copied().filter(|&pid| pid != 0).collect();
        child_pids.sort_unstable();
        for &pid in &child_pids {
            if let Some(proc) = self.procs.get(&pid)
                && let ProcState::Waiting(WaitState::HostIo { cancel, .. }) = &proc.state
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
        ControlledOutcome::Stopped(Defect {
            reason: "internal error: scheduler deadlock".to_string(),
            limit_name: None,
            limit: 0,
            detail: None,
            frames: Vec::new(),
            variables: Vec::new(),
            variables_unavailable: false,
        })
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
        let has_cancel = self.keep_running.is_some();
        let wait_dur = match (next_timer_wait, has_cancel) {
            (Some(d), true) => d.min(Duration::from_millis(REAL_CANCEL_POLL_MS)),
            (Some(d), false) => d,
            (None, true) => Duration::from_millis(REAL_CANCEL_POLL_MS),
            (None, false) => Duration::from_millis(50),
        };
        let mut received = None;
        if let SchedulerDriver::Real {
            rx: Some(rx),
            in_flight,
            ..
        } = &mut self.driver
            && *in_flight > 0
        {
            if let Ok(done) = rx.recv_timeout(wait_dur) {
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
            while let Ok(done) = rx.try_recv() {
                *in_flight = in_flight.saturating_sub(1);
                completed.push(done);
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
        let res = finish_blocking_io(
            proc.heap.as_heap(),
            &self.image.file.types,
            pending,
            completion.done,
        );
        match res {
            Ok(val) => {
                complete_host_op(&self.image.file, proc, dest_reg, next_pc, val);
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

        let (step_outcome, steps_done, work_left) = {
            let observer = if pid == 0 {
                self.observer.as_deref_mut()
            } else {
                None
            };
            let mut ctx = ExecCtx {
                file: &self.image.file,
                decoded: &self.image.decoded,
                constants: &self.image.constants,
                captureless: &self.image.captureless_closures,
                globals: Globals::ReadOnly(&self.image.globals),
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
                trace: self.image.trace.as_ref(),
                observer,
                pause_at_step: None,
                steps_done: 0,
                captured: None,
                inspect_target: None,
                inspected: None,
            };
            let outcome = ctx.run_step();
            (outcome, ctx.steps_done, ctx.work_remaining)
        };
        self.total_steps = self.total_steps.saturating_add(steps_done);
        self.work_remaining = work_left;

        self.procs.insert(pid, proc);
        self.drain_dropped_mailboxes();

        match step_outcome {
            StepOutcome::Yielded => {
                if let SchedulerDriver::Simulated(sim) = &mut self.driver {
                    sim.virtual_now_us = sim.virtual_now_us.saturating_add(SIM_PREEMPT_TICK_US);
                }
                if self.procs.contains_key(&pid) {
                    self.ready_queue.push_back(pid);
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
            StepOutcome::Done(outcome) => {
                self.handle_process_done(pid, outcome);
            }
        }
    }

    fn handle_process_done(&mut self, pid: u64, outcome: ControlledOutcome) {
        if pid == 0 {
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
                ExitReason::Stopped(msg)
            }
            ControlledOutcome::Stopped(defect) => {
                if defect.limit_name == Some("--max-heap")
                    || defect.reason.contains("running out of memory")
                {
                    ExitReason::OutOfMemory
                } else if let Some(detail) = defect.detail {
                    ExitReason::Stopped(detail)
                } else {
                    ExitReason::Stopped(defect.reason)
                }
            }
            ControlledOutcome::Cancelled => {
                if self.work_remaining == Some(0) {
                    let defect = self.build_proc_defect(
                        0,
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
                pending: suspend.pending,
                cancel: suspend.cancel,
                dest_reg: suspend.dest_reg,
                next_pc: suspend.next_pc,
            });
        }
        self.driver.submit_io(pid, io_id, work);
    }

    fn handle_clock_sleep(&mut self, pid: u64, req: ClockSleepRequest) {
        if req.duration_us == 0 {
            if let Some(proc) = self.procs.get_mut(&pid) {
                complete_host_op(
                    &self.image.file,
                    proc,
                    req.dest_reg,
                    req.next_pc,
                    Value::Unit,
                );
            }
            self.ready_queue.push_back(pid);
            return;
        }
        if req.is_fake && !self.driver.is_simulated() {
            if let Err(err) = clock_advance_fake(&req.clock_val, req.duration_us) {
                self.handle_host_error(pid, err);
                return;
            }
            if let Some(proc) = self.procs.get_mut(&pid) {
                complete_host_op(
                    &self.image.file,
                    proc,
                    req.dest_reg,
                    req.next_pc,
                    Value::Unit,
                );
            }
            self.ready_queue.push_back(pid);
            return;
        }
        let target_fake_time_us = if req.is_fake {
            clock_fake_now(&req.clock_val).map(|now| now.saturating_add(req.duration_us))
        } else {
            None
        };
        let deadline = self.driver.now_us().saturating_add(req.duration_us as u64);
        let timer_id = self.schedule_timer(
            deadline,
            TimerEvent::SleepWake {
                pid,
                clock_val: req.is_fake.then_some(req.clock_val),
                target_fake_time_us,
                dest_reg: req.dest_reg,
                next_pc: req.next_pc,
            },
        );
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.state = ProcState::Waiting(WaitState::Sleep { timer_id });
        }
    }

    fn handle_process_op(&mut self, pid: u64, req: ProcessOpRequest) {
        self.drain_dropped_mailboxes();
        match req.op {
            HostOpId::ProcessesSpawn => self.op_spawn(pid, req, false),
            HostOpId::ProcessesSpawnLinked => self.op_spawn(pid, req, true),
            HostOpId::ProcessesOpenMailbox => self.op_open_mailbox(pid, req),
            HostOpId::ProcessesMaxChildren => self.op_max_children(pid, req),
            HostOpId::ProcessesMonitor => self.op_monitor(pid, req),
            HostOpId::ProcessesDemonitor => self.op_demonitor(pid, req),
            HostOpId::ProcessesLink => self.op_link(pid, req),
            HostOpId::ProcessesUnlink => self.op_unlink(pid, req),
            HostOpId::ProcessesStop => self.op_stop(pid, req),
            HostOpId::ProcessesSelfId => self.op_self_id(pid, req),
            HostOpId::ProcessesAlive => self.op_processes_alive(pid, req),
            HostOpId::ProcessesSimulated => self.op_simulated(pid, req),
            HostOpId::PidSend => self.op_pid_send(pid, req),
            HostOpId::PidSendWait => self.op_pid_send_wait(pid, req),
            HostOpId::PidAlive => self.op_pid_alive(pid, req),
            HostOpId::PidId => self.op_pid_id(pid, req),
            HostOpId::MailboxReceive => self.op_mailbox_receive(pid, req, false),
            HostOpId::MailboxReceiveSignal => self.op_mailbox_receive(pid, req, true),
            HostOpId::MailboxTrapExits => self.op_mailbox_trap_exits(pid, req),
            HostOpId::MailboxLen => self.op_mailbox_len(pid, req),
            HostOpId::MailboxClose => self.op_mailbox_close(pid, req),
            _ => unreachable!("non-process op dispatched to handle_process_op"),
        }
    }

    fn bind_processes_cap(&mut self, val: &Value) -> Option<Rc<ProcessesCap>> {
        let cap = val.as_capability();
        let inner = cap.inner.clone().downcast::<ProcessesCap>().ok()?;
        let bound = inner.scheduler_id.get();
        if bound == 0 {
            inner.scheduler_id.set(self.scheduler_id);
            if let Some(seed) = inner.simulated_seed
                && !self.forced_sim
                && !self.driver.is_simulated()
                && self.live_children == 0
                && self.mailboxes.is_empty()
            {
                self.driver = SchedulerDriver::Simulated(SimDriver::new(seed));
            }
            Some(inner)
        } else if bound == self.scheduler_id {
            Some(inner)
        } else {
            None
        }
    }

    fn op_simulated(&mut self, pid: u64, req: ProcessOpRequest) {
        let seed = req.args[0].as_int() as u64;
        if !self.forced_sim && self.live_children == 0 && self.mailboxes.is_empty() {
            self.driver = SchedulerDriver::Simulated(SimDriver::new(seed));
        }
        let Some(proc) = self.procs.get_mut(&pid) else {
            return;
        };
        let cap = proc.heap.as_heap().alloc_capability(
            Capability::Processes,
            req.result_ty,
            Rc::new(ProcessesCap {
                scheduler_id: Cell::new(self.scheduler_id),
                simulated_seed: Some(seed),
                budget: ChildBudget::root(),
            }),
        );
        self.finish_op_result(pid, req.dest_reg, req.next_pc, cap);
    }

    fn op_self_id(&mut self, pid: u64, req: ProcessOpRequest) {
        let _ = self.bind_processes_cap(&req.args[0]);
        let Some(proc) = self.procs.get_mut(&pid) else {
            return;
        };
        let val = proc.heap.as_heap().alloc_capability(
            Capability::ProcessId,
            req.result_ty,
            Rc::new(pid),
        );
        self.finish_op_result(pid, req.dest_reg, req.next_pc, val);
    }

    fn op_processes_alive(&mut self, pid: u64, req: ProcessOpRequest) {
        let alive = if self.bind_processes_cap(&req.args[0]).is_some() {
            let target = *req.args[1]
                .as_capability()
                .inner
                .downcast_ref::<u64>()
                .unwrap_or(&u64::MAX);
            self.procs.contains_key(&target)
        } else {
            false
        };
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Bool(alive));
    }

    fn op_max_children(&mut self, pid: u64, req: ProcessOpRequest) {
        let Some(cap) = self.bind_processes_cap(&req.args[0]) else {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_SHUTDOWN,
            );
            return;
        };
        let limit = req.args[1].as_int();
        if limit < 0 || limit > i64::from(cap.budget.limit) {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_INVALID_OPTIONS,
            );
            return;
        }
        let ok_ty = self.image.file.types.get(req.result_ty).cases[0].fields[0].ty;
        let narrowed = Rc::new(ProcessesCap {
            scheduler_id: Cell::new(self.scheduler_id),
            simulated_seed: cap.simulated_seed,
            budget: cap.budget.narrow(limit as u32),
        });
        let val = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let heap = proc.heap.as_heap();
            heap.alloc_capability(Capability::Processes, ok_ty, narrowed)
                .and_then(|v| heap.make_result(&self.image.file.types, req.result_ty, Ok(v)))
        };
        self.finish_op_result(pid, req.dest_reg, req.next_pc, val);
    }

    fn op_open_mailbox(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_none() {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_SHUTDOWN,
            );
            return;
        }
        let capacity = req.args[1].as_int();
        if capacity < 1 || capacity > MO_LIMIT_PROCESS_MAX_MAILBOX as i64 {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_INVALID_OPTIONS,
            );
            return;
        }
        if self.mailboxes.len() >= MO_LIMIT_PROCESS_MAX_MAILBOXES as usize {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_TOO_MANY_MAILBOXES,
            );
            return;
        }
        let types = &self.image.file.types;
        let tuple_ty = types.get(req.result_ty).cases[0].fields[0].ty;
        let tuple_def = types.get(tuple_ty);
        let pid_ty = tuple_def.parameters[0];
        let mbox_ty = tuple_def.parameters[1];
        let Some(tuple_layout) = types.find_tuple_layout(tuple_ty) else {
            self.fail_internal(pid, "missing tuple layout for open_mailbox");
            return;
        };

        let mailbox_id = self.next_mailbox_id;
        self.next_mailbox_id += 1;
        let closed = Rc::new(Cell::new(false));
        let pid_val = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let heap = proc.heap.as_heap();
            let pid_cap = heap.alloc_capability(
                Capability::Pid,
                pid_ty,
                Rc::new(ProcessPid {
                    mailbox_id,
                    owner_pid: pid,
                    scheduler_id: self.scheduler_id,
                }),
            );
            pid_cap.and_then(|p| {
                let m = heap.alloc_capability(
                    Capability::Mailbox,
                    mbox_ty,
                    Rc::new(MailboxHandle {
                        mailbox_id,
                        owner_pid: pid,
                        scheduler_id: self.scheduler_id,
                        closed: Rc::clone(&closed),
                        on_drop: Rc::clone(&self.dropped_mailboxes),
                    }),
                )?;
                let tup = heap.construct(types, tuple_layout, vec![p, m])?;
                heap.make_result(types, req.result_ty, Ok(tup))
            })
        };
        match pid_val {
            Ok(val) => {
                self.mailboxes.insert(
                    mailbox_id,
                    MailboxSlot {
                        owner_pid: pid,
                        capacity: capacity as usize,
                        queue: VecDeque::new(),
                        data_count: 0,
                        closed,
                        send_waiters: VecDeque::new(),
                        recv_waiter: None,
                        attached_monitors: BTreeSet::new(),
                    },
                );
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.owned_mailboxes.push(mailbox_id);
                }
                self.finish_op_ok(pid, req.dest_reg, req.next_pc, val);
            }
            Err(_) => {
                closed.set(true);
                self.handle_oom(pid);
            }
        }
    }

    fn op_spawn(&mut self, pid: u64, req: ProcessOpRequest, linked: bool) {
        let Some(cap) = self.bind_processes_cap(&req.args[0]) else {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_SHUTDOWN,
            );
            return;
        };
        let opts = &req.args[1];
        let (capacity, max_heap_bytes) = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let heap = proc.heap.as_heap();
            (
                heap.extract_field(opts, 0).as_int(),
                heap.extract_field(opts, 1).as_int(),
            )
        };
        if capacity < 1 || capacity > MO_LIMIT_PROCESS_MAX_MAILBOX as i64 || max_heap_bytes < 1 {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_INVALID_OPTIONS,
            );
            return;
        }
        if self.live_children >= MO_LIMIT_PROCESS_MAX_CHILDREN as usize || !cap.budget.can_reserve()
        {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_TOO_MANY_CHILDREN,
            );
            return;
        }
        if linked
            && self
                .procs
                .get(&pid)
                .is_some_and(|p| p.links.len() >= MO_LIMIT_PROCESS_MAX_LINKS as usize)
        {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_TOO_MANY_CHILDREN,
            );
            return;
        }
        if self.mailboxes.len() >= MO_LIMIT_PROCESS_MAX_MAILBOXES as usize {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_TOO_MANY_MAILBOXES,
            );
            return;
        }

        let seed = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            WorkerClosureSeed::snapshot(
                proc.heap.as_heap(),
                &self.image.file,
                self.host,
                &req.args[2],
            )
        };
        let seed = match seed {
            Ok(s) => s,
            Err(SpawnSeedError::OutOfMemory) => {
                self.handle_oom(pid);
                return;
            }
            Err(_) => {
                self.finish_spawn_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    SPAWN_ERR_INVALID_OPTIONS,
                );
                return;
            }
        };

        let child_pid = self.next_pid;
        self.next_pid += 1;
        let mailbox_id = self.next_mailbox_id;
        self.next_mailbox_id += 1;
        let closed = Rc::new(Cell::new(false));

        let types = &self.image.file.types;
        let ok_pid_ty = types.get(req.result_ty).cases[0].fields[0].ty;
        let fn_def = &self.image.file.functions[seed.function as usize];
        let mbox_ty = fn_def.parameters[0].ty;

        let parent_result = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let heap = proc.heap.as_heap();
            heap.alloc_capability(
                Capability::Pid,
                ok_pid_ty,
                Rc::new(ProcessPid {
                    mailbox_id,
                    owner_pid: child_pid,
                    scheduler_id: self.scheduler_id,
                }),
            )
            .and_then(|v| heap.make_result(types, req.result_ty, Ok(v)))
        };
        let parent_val = match parent_result {
            Ok(v) => v,
            Err(_) => {
                self.handle_oom(pid);
                return;
            }
        };

        cap.budget.reserve();
        self.live_children += 1;

        self.mailboxes.insert(
            mailbox_id,
            MailboxSlot {
                owner_pid: child_pid,
                capacity: capacity as usize,
                queue: VecDeque::new(),
                data_count: 0,
                closed: Rc::clone(&closed),
                send_waiters: VecDeque::new(),
                recv_waiter: None,
                attached_monitors: BTreeSet::new(),
            },
        );

        let child_heap_limit = usize::try_from(max_heap_bytes)
            .unwrap_or(self.root_limits.heap_size)
            .min(self.root_limits.heap_size);
        let child_limits = Limits {
            stack_size: self.root_limits.stack_size,
            call_depth: self.root_limits.call_depth,
            heap_size: child_heap_limit,
        };
        let child_heap = Heap::new_with_hash_key(child_heap_limit, self.root_hash_key);

        let child_init = (|| -> Result<(VmStack, usize), ExitReason> {
            let stack_bytes = frame_size_bytes(fn_def.register_types.len());
            if child_limits.call_depth < 1 || stack_bytes > child_limits.stack_size {
                return Err(ExitReason::Stopped("out of stack".to_string()));
            }
            let mbox_val = child_heap
                .alloc_capability(
                    Capability::Mailbox,
                    mbox_ty,
                    Rc::new(MailboxHandle {
                        mailbox_id,
                        owner_pid: child_pid,
                        scheduler_id: self.scheduler_id,
                        closed: Rc::clone(&closed),
                        on_drop: Rc::clone(&self.dropped_mailboxes),
                    }),
                )
                .map_err(|_| ExitReason::OutOfMemory)?;
            let closure_val =
                seed.restore(&child_heap, types, self.host)
                    .map_err(|err| match err {
                        SpawnSeedError::OutOfMemory => ExitReason::OutOfMemory,
                        _ => ExitReason::Stopped("failed to restore worker closure".to_string()),
                    })?;
            let mut stack = VmStack::with_initial_frame(
                &self.image.file,
                seed.function,
                vec![mbox_val],
                stack_bytes,
            );
            let env_slot = fn_def.parameters.len();
            if env_slot < stack.regs.len() {
                stack.regs[env_slot] = closure_val;
                stack.states[env_slot] = RegState::Owned;
            }
            Ok((stack, stack_bytes))
        })();

        let mut links = BTreeSet::new();
        if linked {
            links.insert(pid);
            if let Some(parent) = self.procs.get_mut(&pid) {
                parent.links.insert(child_pid);
            }
        }

        if let Some(ref cell) = self.image.trace {
            let mut tr = cell.borrow_mut();
            if let Some(ref mut entered) = tr.entered
                && let Some(slot) = entered.get_mut(seed.function as usize)
            {
                *slot = true;
            }
        }

        if let SchedulerDriver::Simulated(sim) = &mut self.driver {
            sim.log(format!("spawn p{child_pid} from=p{pid} linked={linked}"));
        }

        match child_init {
            Ok((stack, stack_bytes)) => {
                self.procs.insert(
                    child_pid,
                    ProcessVm {
                        heap: ProcHeap::Owned(child_heap),
                        limits: child_limits,
                        stack,
                        stack_bytes,
                        state: ProcState::Runnable,
                        owned_mailboxes: vec![mailbox_id],
                        trap_exits_mailbox: None,
                        links,
                        outgoing_monitors: BTreeSet::new(),
                        incoming_monitors: BTreeSet::new(),
                        stop_waiters: Vec::new(),
                        budget: Some(Rc::clone(&cap.budget)),
                    },
                );
                self.ready_queue.push_back(child_pid);
                self.finish_op_ok(pid, req.dest_reg, req.next_pc, parent_val);
            }
            Err(reason) => {
                let empty_stack = VmStack {
                    frames: Vec::new(),
                    regs: Vec::new(),
                    states: Vec::new(),
                    scratch_args: Vec::new(),
                };
                self.procs.insert(
                    child_pid,
                    ProcessVm {
                        heap: ProcHeap::Owned(child_heap),
                        limits: child_limits,
                        stack: empty_stack,
                        stack_bytes: 0,
                        state: ProcState::Runnable,
                        owned_mailboxes: vec![mailbox_id],
                        trap_exits_mailbox: None,
                        links,
                        outgoing_monitors: BTreeSet::new(),
                        incoming_monitors: BTreeSet::new(),
                        stop_waiters: Vec::new(),
                        budget: Some(Rc::clone(&cap.budget)),
                    },
                );
                self.finish_op_ok(pid, req.dest_reg, req.next_pc, parent_val);
                self.terminate_process(child_pid, reason);
            }
        }
    }

    fn op_monitor(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_none() {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_ALIVE,
            );
            return;
        }
        let Some(mbox) = req.args[1]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
        else {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
            );
            return;
        };
        let mailbox_id = mbox.mailbox_id;
        if mbox.scheduler_id != self.scheduler_id
            || mbox.owner_pid != pid
            || !self.mailboxes.contains_key(&mailbox_id)
        {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
            );
            return;
        }
        if self
            .procs
            .get(&pid)
            .is_some_and(|p| p.outgoing_monitors.len() >= MO_LIMIT_PROCESS_MAX_MONITORS as usize)
        {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_TOO_MANY_MONITORS,
            );
            return;
        }
        let target_pid = *req.args[2]
            .as_capability()
            .inner
            .downcast_ref::<u64>()
            .unwrap_or(&u64::MAX);

        let monitor_id = self.next_monitor_id;
        self.next_monitor_id += 1;

        let ok_ty = self.image.file.types.get(req.result_ty).cases[0].fields[0].ty;
        let res = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let heap = proc.heap.as_heap();
            heap.alloc_capability(Capability::MonitorRef, ok_ty, Rc::new(monitor_id))
                .and_then(|v| heap.make_result(&self.image.file.types, req.result_ty, Ok(v)))
        };
        let val = match res {
            Ok(v) => v,
            Err(_) => {
                self.handle_oom(pid);
                return;
            }
        };

        if self.procs.contains_key(&target_pid) {
            self.monitors.insert(
                monitor_id,
                MonitorEntry {
                    watcher_pid: pid,
                    dest_mailbox_id: mailbox_id,
                    target_pid,
                },
            );
            if let Some(watcher) = self.procs.get_mut(&pid) {
                watcher.outgoing_monitors.insert(monitor_id);
            }
            if let Some(target) = self.procs.get_mut(&target_pid) {
                target.incoming_monitors.insert(monitor_id);
            }
            if let Some(slot) = self.mailboxes.get_mut(&mailbox_id) {
                slot.attached_monitors.insert(monitor_id);
            }
        } else {
            let reason = self
                .last_exit_reasons
                .get(&target_pid)
                .cloned()
                .unwrap_or(ExitReason::Killed);
            self.enqueue_signal(
                mailbox_id,
                SignalKind::Down {
                    monitor_id,
                    target_pid,
                    reason,
                },
            );
        }
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, val);
    }

    fn op_demonitor(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_some()
            && let Some(&monitor_id) = req.args[1].as_capability().inner.downcast_ref::<u64>()
        {
            if let Some(entry) = self.monitors.remove(&monitor_id) {
                if let Some(w) = self.procs.get_mut(&entry.watcher_pid) {
                    w.outgoing_monitors.remove(&monitor_id);
                }
                if let Some(t) = self.procs.get_mut(&entry.target_pid) {
                    t.incoming_monitors.remove(&monitor_id);
                }
                if let Some(slot) = self.mailboxes.get_mut(&entry.dest_mailbox_id) {
                    slot.attached_monitors.remove(&monitor_id);
                }
            }
            if let Some(proc) = self.procs.get(&pid) {
                for &mbox_id in &proc.owned_mailboxes {
                    if let Some(slot) = self.mailboxes.get_mut(&mbox_id) {
                        slot.queue.retain(|item| {
                            !matches!(
                                item,
                                MailboxEntry::Signal(SignalKind::Down { monitor_id: id, .. })
                                    if *id == monitor_id
                            )
                        });
                    }
                }
            }
        }
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
    }

    fn op_link(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_none() {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_ALIVE,
            );
            return;
        }
        let target_pid = *req.args[1]
            .as_capability()
            .inner
            .downcast_ref::<u64>()
            .unwrap_or(&u64::MAX);
        if target_pid == pid {
            self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
            return;
        }
        if !self.procs.contains_key(&target_pid) {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_ALIVE,
            );
            return;
        }
        let already_linked = self
            .procs
            .get(&pid)
            .is_some_and(|p| p.links.contains(&target_pid));
        if !already_linked {
            let caller_full = self
                .procs
                .get(&pid)
                .is_some_and(|p| p.links.len() >= MO_LIMIT_PROCESS_MAX_LINKS as usize);
            let target_full = self
                .procs
                .get(&target_pid)
                .is_some_and(|p| p.links.len() >= MO_LIMIT_PROCESS_MAX_LINKS as usize);
            if caller_full || target_full {
                self.finish_proc_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    PROC_ERR_TOO_MANY_LINKS,
                );
                return;
            }
            if let Some(caller) = self.procs.get_mut(&pid) {
                caller.links.insert(target_pid);
            }
            if let Some(target) = self.procs.get_mut(&target_pid) {
                target.links.insert(pid);
            }
        }
        self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
    }

    fn op_unlink(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_some()
            && let Some(&target_pid) = req.args[1].as_capability().inner.downcast_ref::<u64>()
        {
            if let Some(caller) = self.procs.get_mut(&pid) {
                caller.links.remove(&target_pid);
            }
            if let Some(target) = self.procs.get_mut(&target_pid) {
                target.links.remove(&pid);
            }
        }
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
    }

    fn op_stop(&mut self, pid: u64, req: ProcessOpRequest) {
        let timeout_us = req.args[2].as_duration();
        if timeout_us < 0 {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_INVALID_TIMEOUT,
            );
            return;
        }
        if self.bind_processes_cap(&req.args[0]).is_none() {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_ALIVE,
            );
            return;
        }
        let target_pid = *req.args[1]
            .as_capability()
            .inner
            .downcast_ref::<u64>()
            .unwrap_or(&u64::MAX);
        if !self.procs.contains_key(&target_pid) {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_ALIVE,
            );
            return;
        }
        if target_pid == pid {
            if pid == 0 {
                self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
            } else {
                self.terminate_process(pid, ExitReason::Killed);
            }
            return;
        }
        let trap_mbox = self
            .procs
            .get(&target_pid)
            .and_then(|p| p.trap_exits_mailbox)
            .filter(|id| self.mailboxes.contains_key(id));
        if let Some(mbox_id) = trap_mbox
            && timeout_us > 0
        {
            self.enqueue_signal(
                mbox_id,
                SignalKind::Exit {
                    from_pid: pid,
                    reason: ExitReason::Stopped("shutdown".to_string()),
                },
            );
            let deadline = self.driver.now_us().saturating_add(timeout_us as u64);
            let timer_id = self.schedule_timer(deadline, TimerEvent::StopEscalation { target_pid });
            if let Some(target) = self.procs.get_mut(&target_pid) {
                target.stop_waiters.push(StopWaiter {
                    caller_pid: pid,
                    dest_reg: req.dest_reg,
                    result_ty: req.result_ty,
                    next_pc: req.next_pc,
                    timer_id,
                });
            }
            if let Some(caller) = self.procs.get_mut(&pid) {
                caller.state = ProcState::Waiting(WaitState::Stopping {
                    target_pid,
                    timer_id,
                });
            }
            return;
        }

        self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
        self.terminate_process(target_pid, ExitReason::Killed);
    }

    fn op_pid_alive(&mut self, pid: u64, req: ProcessOpRequest) {
        let alive = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<ProcessPid>()
            .is_some_and(|p| {
                p.scheduler_id == self.scheduler_id
                    && self.mailboxes.contains_key(&p.mailbox_id)
                    && self.procs.contains_key(&p.owner_pid)
            });
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Bool(alive));
    }

    fn op_pid_id(&mut self, pid: u64, req: ProcessOpRequest) {
        let owner_pid = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<ProcessPid>()
            .map_or(0, |p| p.owner_pid);
        let val = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            proc.heap.as_heap().alloc_capability(
                Capability::ProcessId,
                req.result_ty,
                Rc::new(owner_pid),
            )
        };
        self.finish_op_result(pid, req.dest_reg, req.next_pc, val);
    }

    fn op_pid_send(&mut self, pid: u64, req: ProcessOpRequest) {
        let Some(&target) = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<ProcessPid>()
        else {
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_DEAD);
            return;
        };
        if target.scheduler_id != self.scheduler_id
            || !self.mailboxes.contains_key(&target.mailbox_id)
        {
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_DEAD);
            return;
        }
        let bytes = match encode_message(
            &self.image.file.types,
            req.arg_types[1],
            &req.args[1],
            MO_LIMIT_PROCESS_MAX_MSG_BYTES as usize,
        ) {
            Ok(b) => b,
            Err(SavedError::TooLarge) => {
                self.finish_send_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    SEND_ERR_TOO_LARGE,
                );
                return;
            }
            Err(_) => {
                self.fail_internal(pid, "failed to encode process message");
                return;
            }
        };
        let is_full = self
            .mailboxes
            .get(&target.mailbox_id)
            .is_none_or(|m| m.data_count >= m.capacity);
        if is_full {
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_FULL);
            return;
        }
        self.enqueue_data(target.mailbox_id, pid, bytes);
        self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
    }

    fn op_pid_send_wait(&mut self, pid: u64, req: ProcessOpRequest) {
        let timeout_us = req.args[2].as_duration();
        if timeout_us < 0 {
            self.fail_bug(pid, "negative timeout duration");
            return;
        }
        let Some(&target) = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<ProcessPid>()
        else {
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_DEAD);
            return;
        };
        if target.scheduler_id != self.scheduler_id
            || !self.mailboxes.contains_key(&target.mailbox_id)
        {
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_DEAD);
            return;
        }
        let bytes = match encode_message(
            &self.image.file.types,
            req.arg_types[1],
            &req.args[1],
            MO_LIMIT_PROCESS_MAX_MSG_BYTES as usize,
        ) {
            Ok(b) => b,
            Err(SavedError::TooLarge) => {
                self.finish_send_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    SEND_ERR_TOO_LARGE,
                );
                return;
            }
            Err(_) => {
                self.fail_internal(pid, "failed to encode process message");
                return;
            }
        };
        let has_room = self
            .mailboxes
            .get(&target.mailbox_id)
            .is_some_and(|m| m.data_count < m.capacity && m.send_waiters.is_empty());
        if has_room {
            self.enqueue_data(target.mailbox_id, pid, bytes);
            self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
            return;
        }
        if timeout_us == 0 {
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_FULL);
            return;
        }
        let waiter_id = self.next_waiter_id;
        self.next_waiter_id += 1;
        let deadline = self.driver.now_us().saturating_add(timeout_us as u64);
        let timer_id = self.schedule_timer(
            deadline,
            TimerEvent::SendWaitTimeout {
                pid,
                mailbox_id: target.mailbox_id,
                waiter_id,
                dest_reg: req.dest_reg,
                result_ty: req.result_ty,
                next_pc: req.next_pc,
            },
        );
        if let Some(slot) = self.mailboxes.get_mut(&target.mailbox_id) {
            slot.send_waiters.push_back(SendWaiter {
                waiter_id,
                sender_pid: pid,
                bytes,
                dest_reg: req.dest_reg,
                result_ty: req.result_ty,
                next_pc: req.next_pc,
                timer_id,
            });
        }
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.state = ProcState::Waiting(WaitState::SendWait {
                mailbox_id: target.mailbox_id,
                waiter_id,
                timer_id,
            });
        }
    }

    fn op_mailbox_receive(&mut self, pid: u64, req: ProcessOpRequest, want_signals: bool) {
        let timeout_us = req.args[1].as_duration();
        if timeout_us < 0 {
            self.fail_bug(pid, "negative timeout duration");
            return;
        }
        let Some(mbox) = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
        else {
            self.finish_recv_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                RECV_ERR_CLOSED,
            );
            return;
        };
        let mailbox_id = mbox.mailbox_id;
        if mbox.scheduler_id != self.scheduler_id
            || mbox.owner_pid != pid
            || !self.mailboxes.contains_key(&mailbox_id)
        {
            self.finish_recv_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                RECV_ERR_CLOSED,
            );
            return;
        }
        if self.has_ready_entry(mailbox_id, want_signals) {
            if self.complete_pending_receive(
                pid,
                mailbox_id,
                want_signals,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
            ) {
                self.ready_queue.push_back(pid);
            }
            return;
        }
        if timeout_us == 0 {
            self.finish_recv_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                RECV_ERR_TIMED_OUT,
            );
            return;
        }
        let deadline = self.driver.now_us().saturating_add(timeout_us as u64);
        let timer_id = self.schedule_timer(
            deadline,
            TimerEvent::ReceiveTimeout {
                pid,
                mailbox_id,
                dest_reg: req.dest_reg,
                result_ty: req.result_ty,
                next_pc: req.next_pc,
            },
        );
        if let Some(slot) = self.mailboxes.get_mut(&mailbox_id) {
            slot.recv_waiter = Some(RecvWaiter {
                want_signals,
                dest_reg: req.dest_reg,
                result_ty: req.result_ty,
                next_pc: req.next_pc,
                timer_id,
            });
        }
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.state = ProcState::Waiting(WaitState::Receive {
                mailbox_id,
                timer_id,
            });
        }
    }

    fn op_mailbox_trap_exits(&mut self, pid: u64, req: ProcessOpRequest) {
        let Some(mbox) = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
        else {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
            );
            return;
        };
        let mailbox_id = mbox.mailbox_id;
        if mbox.scheduler_id != self.scheduler_id
            || mbox.owner_pid != pid
            || !self.mailboxes.contains_key(&mailbox_id)
        {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
            );
            return;
        }
        let enabled = req.args[1].as_bool();
        if let Some(proc) = self.procs.get_mut(&pid) {
            if enabled {
                proc.trap_exits_mailbox = Some(mailbox_id);
            } else if proc.trap_exits_mailbox == Some(mailbox_id) {
                proc.trap_exits_mailbox = None;
            }
        }
        self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
    }

    fn op_mailbox_len(&mut self, pid: u64, req: ProcessOpRequest) {
        let len = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
            .filter(|m| m.scheduler_id == self.scheduler_id && m.owner_pid == pid)
            .and_then(|m| self.mailboxes.get(&m.mailbox_id))
            .map_or(0, |slot| slot.data_count as i64);
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Int(len));
    }

    fn op_mailbox_close(&mut self, pid: u64, req: ProcessOpRequest) {
        if let Some(mbox) = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
            && mbox.scheduler_id == self.scheduler_id
            && mbox.owner_pid == pid
        {
            self.close_mailbox(mbox.mailbox_id);
        }
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
    }

    fn has_ready_entry(&self, mailbox_id: u64, want_signals: bool) -> bool {
        let Some(slot) = self.mailboxes.get(&mailbox_id) else {
            return false;
        };
        if want_signals {
            !slot.queue.is_empty()
        } else {
            slot.data_count > 0
        }
    }

    fn pop_mailbox_entry(&mut self, mailbox_id: u64, want_signals: bool) -> Option<MailboxEntry> {
        let slot = self.mailboxes.get_mut(&mailbox_id)?;
        let can_reorder = matches!(
            &self.driver,
            SchedulerDriver::Simulated(sim) if sim.config.enable_reorder
        );
        if !can_reorder || slot.queue.len() <= 1 {
            if want_signals {
                let entry = slot.queue.pop_front()?;
                if matches!(entry, MailboxEntry::Data { .. }) {
                    slot.data_count = slot.data_count.saturating_sub(1);
                }
                return Some(entry);
            }
            let pos = slot
                .queue
                .iter()
                .position(|item| matches!(item, MailboxEntry::Data { .. }))?;
            let entry = slot.queue.remove(pos)?;
            slot.data_count = slot.data_count.saturating_sub(1);
            return Some(entry);
        }
        let mut eligible = Vec::new();
        let mut seen_origins = BTreeSet::new();
        for (idx, item) in slot.queue.iter().enumerate() {
            if want_signals {
                if seen_origins.insert(item.origin_pid()) {
                    eligible.push(idx);
                }
            } else if let MailboxEntry::Data { sender, .. } = item
                && seen_origins.insert(*sender)
            {
                eligible.push(idx);
            }
        }
        if eligible.is_empty() {
            return None;
        }
        let pos = if eligible.len() > 1
            && let SchedulerDriver::Simulated(sim) = &mut self.driver
        {
            let choice = sim.pick_index(eligible.len());
            if choice != 0 {
                let chosen = eligible[choice];
                let origin = slot.queue[chosen].origin_pid();
                if sim
                    .try_inject_fault(|| format!("reorder(m{mailbox_id},sender=p{origin})"))
                    .is_some()
                {
                    sim.log(format!("reorder m{mailbox_id} sender=p{origin}"));
                    chosen
                } else {
                    eligible[0]
                }
            } else {
                eligible[0]
            }
        } else {
            eligible[0]
        };
        let entry = slot.queue.remove(pos)?;
        if matches!(entry, MailboxEntry::Data { .. }) {
            slot.data_count = slot.data_count.saturating_sub(1);
        }
        Some(entry)
    }

    fn is_supervised(&self, pid: u64) -> bool {
        if pid == 0 {
            return false;
        }
        let Some(proc) = self.procs.get(&pid) else {
            return false;
        };
        proc.links.iter().any(|linked_pid| {
            self.procs
                .get(linked_pid)
                .is_some_and(|p| p.trap_exits_mailbox.is_some())
        })
    }

    fn should_inject_message_crash(&mut self, pid: u64, mailbox_id: u64) -> bool {
        if pid == 0 {
            return false;
        }
        let (rate, allow_unsupervised) = match &self.driver {
            SchedulerDriver::Simulated(sim) if sim.config.crash_rate_pct > 0 => {
                (sim.config.crash_rate_pct, sim.config.crash_unsupervised)
            }
            _ => return false,
        };
        if !allow_unsupervised && !self.is_supervised(pid) {
            return false;
        }
        if let SchedulerDriver::Simulated(sim) = &mut self.driver {
            let roll = (sim.next_u64() % 100) as u8;
            if roll < rate
                && sim
                    .try_inject_fault(|| format!("crash(p{pid},m{mailbox_id})"))
                    .is_some()
            {
                sim.log(format!("crash p{pid} m{mailbox_id}"));
                return true;
            }
        }
        false
    }

    fn maybe_verify_invariants(&mut self) {
        let verify = matches!(
            &self.driver,
            SchedulerDriver::Simulated(sim) if sim.config.verify_invariants
        );
        if !verify || self.root_outcome.is_some() {
            return;
        }
        if let Err(msg) = self.check_invariants() {
            self.root_outcome = Some(ControlledOutcome::Stopped(Defect {
                reason: format!("internal error: scheduler invariant violated: {msg}"),
                limit_name: None,
                limit: 0,
                detail: None,
                frames: Vec::new(),
                variables: Vec::new(),
                variables_unavailable: false,
            }));
        }
    }

    fn check_invariants(&self) -> Result<(), String> {
        if self.mailboxes.len() > MO_LIMIT_PROCESS_MAX_MAILBOXES as usize {
            return Err(format!(
                "mailbox count {} exceeded limit",
                self.mailboxes.len()
            ));
        }
        if self.live_children > MO_LIMIT_PROCESS_MAX_CHILDREN as usize {
            return Err(format!(
                "live_children {} exceeded limit",
                self.live_children
            ));
        }
        let actual_children = self.procs.keys().filter(|&&p| p != 0).count();
        if actual_children != self.live_children {
            return Err(format!(
                "live_children mismatch: tracked={}, actual={actual_children}",
                self.live_children
            ));
        }
        if self.timers.len() != self.timer_deadlines.len() {
            return Err(format!(
                "timer table mismatch: timers={}, deadlines={}",
                self.timers.len(),
                self.timer_deadlines.len()
            ));
        }
        for (&mbox_id, slot) in &self.mailboxes {
            let actual_data = slot
                .queue
                .iter()
                .filter(|e| matches!(e, MailboxEntry::Data { .. }))
                .count();
            if actual_data != slot.data_count {
                return Err(format!(
                    "mailbox {mbox_id} data_count mismatch: tracked={}, actual={actual_data}",
                    slot.data_count
                ));
            }
            if slot.data_count > slot.capacity {
                return Err(format!(
                    "mailbox {mbox_id} overflow: data_count={} > capacity={}",
                    slot.data_count, slot.capacity
                ));
            }
            if slot.closed.get() {
                return Err(format!("live mailbox {mbox_id} marked closed"));
            }
            let Some(owner) = self.procs.get(&slot.owner_pid) else {
                return Err(format!(
                    "mailbox {mbox_id} owner p{} missing",
                    slot.owner_pid
                ));
            };
            if slot.recv_waiter.is_some()
                && !matches!(
                    owner.state,
                    ProcState::Waiting(WaitState::Receive { mailbox_id, .. })
                        if mailbox_id == mbox_id
                )
            {
                return Err(format!(
                    "mailbox {mbox_id} recv_waiter inconsistent with owner p{} state",
                    slot.owner_pid
                ));
            }
            for &mon_id in &slot.attached_monitors {
                if !self
                    .monitors
                    .get(&mon_id)
                    .is_some_and(|m| m.dest_mailbox_id == mbox_id)
                {
                    return Err(format!(
                        "mailbox {mbox_id} references missing/mismatched monitor {mon_id}"
                    ));
                }
            }
        }
        for (&mon_id, entry) in &self.monitors {
            if !self
                .procs
                .get(&entry.watcher_pid)
                .is_some_and(|p| p.outgoing_monitors.contains(&mon_id))
            {
                return Err(format!(
                    "monitor {mon_id} missing from watcher p{}",
                    entry.watcher_pid
                ));
            }
            if !self
                .procs
                .get(&entry.target_pid)
                .is_some_and(|p| p.incoming_monitors.contains(&mon_id))
            {
                return Err(format!(
                    "monitor {mon_id} missing from target p{}",
                    entry.target_pid
                ));
            }
            if !self
                .mailboxes
                .get(&entry.dest_mailbox_id)
                .is_some_and(|m| m.attached_monitors.contains(&mon_id))
            {
                return Err(format!(
                    "monitor {mon_id} missing from mailbox {}",
                    entry.dest_mailbox_id
                ));
            }
        }
        for (&pid, proc) in &self.procs {
            for &other in &proc.links {
                if !self
                    .procs
                    .get(&other)
                    .is_some_and(|p| p.links.contains(&pid))
                {
                    return Err(format!("asymmetric link p{pid} -> p{other}"));
                }
            }
            for &mon_id in &proc.outgoing_monitors {
                if !self
                    .monitors
                    .get(&mon_id)
                    .is_some_and(|m| m.watcher_pid == pid)
                {
                    return Err(format!("stale outgoing monitor {mon_id} on p{pid}"));
                }
            }
            for &mon_id in &proc.incoming_monitors {
                if !self
                    .monitors
                    .get(&mon_id)
                    .is_some_and(|m| m.target_pid == pid)
                {
                    return Err(format!("stale incoming monitor {mon_id} on p{pid}"));
                }
            }
            for &mbox_id in &proc.owned_mailboxes {
                if !self
                    .mailboxes
                    .get(&mbox_id)
                    .is_some_and(|m| m.owner_pid == pid)
                {
                    return Err(format!("stale owned mailbox {mbox_id} on p{pid}"));
                }
            }
        }
        Ok(())
    }

    fn complete_pending_receive(
        &mut self,
        pid: u64,
        mailbox_id: u64,
        want_signals: bool,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
    ) -> bool {
        let Some(entry) = self.pop_mailbox_entry(mailbox_id, want_signals) else {
            let err_tag = if self.mailboxes.contains_key(&mailbox_id) {
                RECV_ERR_TIMED_OUT
            } else {
                RECV_ERR_CLOSED
            };
            self.write_recv_err_no_push(pid, dest_reg, result_ty, next_pc, err_tag);
            return self.procs.contains_key(&pid);
        };
        if matches!(entry, MailboxEntry::Data { .. })
            && self.should_inject_message_crash(pid, mailbox_id)
        {
            self.terminate_process(pid, ExitReason::SimulatedCrash);
            return false;
        }
        if matches!(entry, MailboxEntry::Data { .. }) {
            self.drain_send_waiters(mailbox_id);
        }
        if let SchedulerDriver::Simulated(sim) = &mut self.driver {
            sim.log(format!("recv p{pid} m{mailbox_id}"));
        }
        let types = &self.image.file.types;
        let built = {
            let Some(proc) = self.procs.get(&pid) else {
                return false;
            };
            let heap = proc.heap.as_heap();
            if !want_signals {
                let MailboxEntry::Data { bytes, .. } = entry else {
                    unreachable!("receive only pops Data");
                };
                let msg_ty = types.get(result_ty).cases[0].fields[0].ty;
                match decode_message(heap, types, msg_ty, &bytes) {
                    Ok(msg) => heap
                        .make_result(types, result_ty, Ok(msg))
                        .map_err(|_| SavedError::Memory),
                    Err(err) => Err(err),
                }
            } else {
                let item_ty = types.get(result_ty).cases[0].fields[0].ty;
                let item_def = types.get(item_ty);
                let item = match entry {
                    MailboxEntry::Data { bytes, .. } => {
                        let msg_ty = item_def.cases[0].fields[0].ty;
                        decode_message(heap, types, msg_ty, &bytes).and_then(|msg| {
                            heap.make_case(types, item_ty, INBOX_TAG_MESSAGE, vec![msg])
                                .map_err(|_| SavedError::Memory)
                        })
                    }
                    MailboxEntry::Signal(SignalKind::Down {
                        monitor_id, reason, ..
                    }) => {
                        let mon_ty = item_def.cases[1].fields[0].ty;
                        let reason_ty = item_def.cases[1].fields[1].ty;
                        (|| -> Result<Value, HeapError> {
                            let mon = heap.alloc_capability(
                                Capability::MonitorRef,
                                mon_ty,
                                Rc::new(monitor_id),
                            )?;
                            let r = build_exit_reason(heap, types, reason_ty, &reason)?;
                            heap.make_case(types, item_ty, INBOX_TAG_DOWN, vec![mon, r])
                        })()
                        .map_err(|_| SavedError::Memory)
                    }
                    MailboxEntry::Signal(SignalKind::Exit { from_pid, reason }) => {
                        let from_ty = item_def.cases[2].fields[0].ty;
                        let reason_ty = item_def.cases[2].fields[1].ty;
                        (|| -> Result<Value, HeapError> {
                            let from = heap.alloc_capability(
                                Capability::ProcessId,
                                from_ty,
                                Rc::new(from_pid),
                            )?;
                            let r = build_exit_reason(heap, types, reason_ty, &reason)?;
                            heap.make_case(types, item_ty, INBOX_TAG_EXIT, vec![from, r])
                        })()
                        .map_err(|_| SavedError::Memory)
                    }
                };
                item.and_then(|val| {
                    heap.make_result(types, result_ty, Ok(val))
                        .map_err(|_| SavedError::Memory)
                })
            }
        };
        match built {
            Ok(val) => {
                if let Some(proc) = self.procs.get_mut(&pid) {
                    complete_host_op(&self.image.file, proc, dest_reg, next_pc, val);
                }
                true
            }
            Err(SavedError::Memory) => {
                self.handle_oom(pid);
                false
            }
            Err(_) => {
                self.fail_internal(pid, "failed to decode process message");
                false
            }
        }
    }

    fn enqueue_data(&mut self, mailbox_id: u64, sender_pid: u64, bytes: Vec<u8>) {
        let Some(slot) = self.mailboxes.get_mut(&mailbox_id) else {
            return;
        };
        slot.queue.push_back(MailboxEntry::Data {
            sender: sender_pid,
            bytes,
        });
        slot.data_count += 1;
        if let SchedulerDriver::Simulated(sim) = &mut self.driver {
            sim.log(format!("send p{sender_pid}->m{mailbox_id}"));
            if sim.config.duplicate_rate_pct > 0 && slot.data_count < slot.capacity {
                let roll = (sim.next_u64() % 100) as u8;
                if roll < sim.config.duplicate_rate_pct
                    && sim
                        .try_inject_fault(|| format!("duplicate(m{mailbox_id},from=p{sender_pid})"))
                        .is_some()
                    && let Some(MailboxEntry::Data { bytes: orig, .. }) = slot.queue.back()
                {
                    let dup_bytes = orig.clone();
                    slot.queue.push_back(MailboxEntry::Data {
                        sender: sender_pid,
                        bytes: dup_bytes,
                    });
                    slot.data_count += 1;
                    sim.log(format!("dup p{sender_pid}->m{mailbox_id}"));
                }
            }
        }
        let owner_pid = slot.owner_pid;
        let wake = slot.recv_waiter.take();
        if let Some(waiter) = wake {
            self.cancel_timer(waiter.timer_id);
            if let Some(proc) = self.procs.get_mut(&owner_pid) {
                proc.state = ProcState::CompletingReceive {
                    mailbox_id,
                    want_signals: waiter.want_signals,
                    dest_reg: waiter.dest_reg,
                    result_ty: waiter.result_ty,
                    next_pc: waiter.next_pc,
                };
                self.ready_queue.push_back(owner_pid);
            }
        }
    }

    fn enqueue_signal(&mut self, mailbox_id: u64, signal: SignalKind) {
        let Some(slot) = self.mailboxes.get_mut(&mailbox_id) else {
            return;
        };
        slot.queue.push_back(MailboxEntry::Signal(signal));
        let owner_pid = slot.owner_pid;
        let wake = if slot.recv_waiter.as_ref().is_some_and(|w| w.want_signals) {
            slot.recv_waiter.take()
        } else {
            None
        };
        if let Some(waiter) = wake {
            self.cancel_timer(waiter.timer_id);
            if let Some(proc) = self.procs.get_mut(&owner_pid) {
                proc.state = ProcState::CompletingReceive {
                    mailbox_id,
                    want_signals: waiter.want_signals,
                    dest_reg: waiter.dest_reg,
                    result_ty: waiter.result_ty,
                    next_pc: waiter.next_pc,
                };
                self.ready_queue.push_back(owner_pid);
            }
        }
    }

    fn drain_send_waiters(&mut self, mailbox_id: u64) {
        loop {
            let next_waiter = {
                let Some(slot) = self.mailboxes.get_mut(&mailbox_id) else {
                    return;
                };
                if slot.data_count >= slot.capacity {
                    return;
                }
                let Some(waiter) = slot.send_waiters.pop_front() else {
                    return;
                };
                waiter
            };
            let valid = self.procs.get(&next_waiter.sender_pid).is_some_and(|p| {
                matches!(
                    p.state,
                    ProcState::Waiting(WaitState::SendWait { waiter_id, .. })
                        if waiter_id == next_waiter.waiter_id
                )
            });
            if !valid {
                continue;
            }
            self.cancel_timer(next_waiter.timer_id);
            if let Some(proc) = self.procs.get_mut(&next_waiter.sender_pid) {
                proc.state = ProcState::Runnable;
            }
            self.enqueue_data(mailbox_id, next_waiter.sender_pid, next_waiter.bytes);
            self.finish_ok_unit(
                next_waiter.sender_pid,
                next_waiter.dest_reg,
                next_waiter.result_ty,
                next_waiter.next_pc,
            );
        }
    }

    fn drain_dropped_mailboxes(&mut self) {
        let dropped: Vec<u64> = self.dropped_mailboxes.borrow_mut().drain(..).collect();
        for mailbox_id in dropped {
            self.close_mailbox(mailbox_id);
        }
    }

    fn close_mailbox(&mut self, mailbox_id: u64) {
        let Some(mut slot) = self.mailboxes.remove(&mailbox_id) else {
            return;
        };
        slot.closed.set(true);
        if let Some(owner) = self.procs.get_mut(&slot.owner_pid) {
            owner.owned_mailboxes.retain(|&id| id != mailbox_id);
            if owner.trap_exits_mailbox == Some(mailbox_id) {
                owner.trap_exits_mailbox = None;
            }
        }
        for mon_id in std::mem::take(&mut slot.attached_monitors) {
            if let Some(entry) = self.monitors.remove(&mon_id) {
                if let Some(w) = self.procs.get_mut(&entry.watcher_pid) {
                    w.outgoing_monitors.remove(&mon_id);
                }
                if let Some(t) = self.procs.get_mut(&entry.target_pid) {
                    t.incoming_monitors.remove(&mon_id);
                }
            }
        }
        if let Some(waiter) = slot.recv_waiter.take() {
            self.cancel_timer(waiter.timer_id);
            if let Some(owner) = self.procs.get_mut(&slot.owner_pid) {
                owner.state = ProcState::Runnable;
            }
            self.finish_recv_err(
                slot.owner_pid,
                waiter.dest_reg,
                waiter.result_ty,
                waiter.next_pc,
                RECV_ERR_CLOSED,
            );
        }
        while let Some(waiter) = slot.send_waiters.pop_front() {
            self.cancel_timer(waiter.timer_id);
            let is_waiting = self.procs.get(&waiter.sender_pid).is_some_and(|p| {
                matches!(
                    p.state,
                    ProcState::Waiting(WaitState::SendWait { waiter_id, .. })
                        if waiter_id == waiter.waiter_id
                )
            });
            if is_waiting {
                if let Some(sender) = self.procs.get_mut(&waiter.sender_pid) {
                    sender.state = ProcState::Runnable;
                }
                self.finish_send_err(
                    waiter.sender_pid,
                    waiter.dest_reg,
                    waiter.result_ty,
                    waiter.next_pc,
                    SEND_ERR_DEAD,
                );
            }
        }
    }

    fn terminate_process(&mut self, initial_pid: u64, initial_reason: ExitReason) {
        let mut queue = VecDeque::new();
        queue.push_back((initial_pid, initial_reason));
        while let Some((dead_pid, reason)) = queue.pop_front() {
            let Some(mut dead) = self.procs.remove(&dead_pid) else {
                continue;
            };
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

            let owned_mboxes = std::mem::take(&mut dead.owned_mailboxes);
            for mbox_id in owned_mboxes {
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
                    self.enqueue_signal(
                        entry.dest_mailbox_id,
                        SignalKind::Down {
                            monitor_id: mon_id,
                            target_pid: dead_pid,
                            reason: reason.clone(),
                        },
                    );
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
                        .trap_exits_mailbox
                        .filter(|id| self.mailboxes.contains_key(id))
                } else {
                    continue;
                };
                if let Some(mbox_id) = trap_mbox {
                    self.enqueue_signal(
                        mbox_id,
                        SignalKind::Exit {
                            from_pid: dead_pid,
                            reason: reason.clone(),
                        },
                    );
                } else if reason != ExitReason::Normal {
                    queue.push_back((linked_pid, reason.clone()));
                }
            }

            if dead_pid == 0 && self.root_outcome.is_none() {
                self.root_outcome = Some(ControlledOutcome::Stopped(Defect {
                    reason: format!("linked process exited: {}", reason.describe()),
                    limit_name: None,
                    limit: 0,
                    detail: None,
                    frames: Vec::new(),
                    variables: Vec::new(),
                    variables_unavailable: false,
                }));
            }
            drop(dead);
            self.drain_dropped_mailboxes();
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
            WaitState::Sleep { timer_id } => {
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
            WaitState::HostIo { cancel, .. } => {
                cancel.store(true, Ordering::Release);
            }
        }
    }

    fn record_exit_reason(&mut self, pid: u64, reason: ExitReason) {
        if self.last_exit_reasons.len() >= MAX_EXIT_HISTORY
            && let Some(oldest) = self.exit_history_order.pop_front()
        {
            self.last_exit_reasons.remove(&oldest);
        }
        self.last_exit_reasons.insert(pid, reason);
        self.exit_history_order.push_back(pid);
    }

    fn schedule_timer(&mut self, deadline_us: u64, event: TimerEvent) -> u64 {
        let timer_id = self.next_timer_id;
        self.next_timer_id += 1;
        self.timers.insert((deadline_us, timer_id), event);
        self.timer_deadlines.insert(timer_id, deadline_us);
        timer_id
    }

    fn cancel_timer(&mut self, timer_id: u64) {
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
                        continue;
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
                        continue;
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
                        continue;
                    }
                    if let (Some(clock), Some(target)) = (clock_val, target_fake_time_us)
                        && let Err(err) = clock_advance_fake_to(&clock, target)
                    {
                        self.handle_host_error(pid, err);
                        continue;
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
            }
        }
    }

    fn finish_op_ok(&mut self, pid: u64, dest_reg: u32, next_pc: u32, val: Value) {
        if let Some(proc) = self.procs.get_mut(&pid) {
            complete_host_op(&self.image.file, proc, dest_reg, next_pc, val);
            self.ready_queue.push_back(pid);
        }
    }

    fn finish_op_result(
        &mut self,
        pid: u64,
        dest_reg: u32,
        next_pc: u32,
        res: Result<Value, HeapError>,
    ) {
        match res {
            Ok(val) => self.finish_op_ok(pid, dest_reg, next_pc, val),
            Err(_) => self.handle_oom(pid),
        }
    }

    fn finish_ok_unit(&mut self, pid: u64, dest_reg: u32, result_ty: u32, next_pc: u32) {
        let res = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            proc.heap
                .as_heap()
                .make_result(&self.image.file.types, result_ty, Ok(Value::Unit))
        };
        self.finish_op_result(pid, dest_reg, next_pc, res);
    }

    fn finish_unit_enum_err(
        &mut self,
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        tag: u32,
        push_ready: bool,
    ) {
        let types = &self.image.file.types;
        let err_ty = types.get(result_ty).cases[1].fields[0].ty;
        let res = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let heap = proc.heap.as_heap();
            heap.make_case(types, err_ty, tag, Vec::new())
                .and_then(|e| heap.make_result(types, result_ty, Err(e)))
        };
        match res {
            Ok(val) => {
                if let Some(proc) = self.procs.get_mut(&pid) {
                    complete_host_op(&self.image.file, proc, dest_reg, next_pc, val);
                    if push_ready {
                        self.ready_queue.push_back(pid);
                    }
                }
            }
            Err(_) => self.handle_oom(pid),
        }
    }

    fn finish_send_err(&mut self, pid: u64, dest_reg: u32, result_ty: u32, next_pc: u32, tag: u32) {
        self.finish_unit_enum_err(pid, dest_reg, result_ty, next_pc, tag, true);
    }

    fn finish_recv_err(&mut self, pid: u64, dest_reg: u32, result_ty: u32, next_pc: u32, tag: u32) {
        self.finish_unit_enum_err(pid, dest_reg, result_ty, next_pc, tag, true);
    }

    fn write_recv_err_no_push(
        &mut self,
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        tag: u32,
    ) {
        self.finish_unit_enum_err(pid, dest_reg, result_ty, next_pc, tag, false);
    }

    fn finish_spawn_err(
        &mut self,
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        tag: u32,
    ) {
        self.finish_unit_enum_err(pid, dest_reg, result_ty, next_pc, tag, true);
    }

    fn finish_proc_err(&mut self, pid: u64, dest_reg: u32, result_ty: u32, next_pc: u32, tag: u32) {
        self.finish_unit_enum_err(pid, dest_reg, result_ty, next_pc, tag, true);
    }

    fn handle_oom(&mut self, pid: u64) {
        if pid == 0 {
            let defect = self.build_proc_defect(
                0,
                "running out of memory".to_string(),
                Some("--max-heap"),
                self.root_limits.heap_size,
                None,
            );
            self.root_outcome = Some(ControlledOutcome::Stopped(defect));
        } else {
            self.terminate_process(pid, ExitReason::OutOfMemory);
        }
    }

    fn fail_bug(&mut self, pid: u64, reason: &str) {
        if pid == 0 {
            let defect = self.build_proc_defect(0, reason.to_string(), None, 0, None);
            self.root_outcome = Some(ControlledOutcome::Stopped(defect));
        } else {
            self.terminate_process(pid, ExitReason::Stopped(reason.to_string()));
        }
    }

    fn fail_internal(&mut self, pid: u64, reason: &str) {
        self.fail_bug(pid, reason);
    }

    fn handle_host_error(&mut self, pid: u64, err: HostError) {
        if pid == 0 {
            let defect = match err {
                HostError::OutOfMemory {
                    value_bytes_limit: false,
                } => oom_defect(self.root_limits.heap_size),
                other => host_error_to_defect(other, self.root_limits.heap_size),
            };
            self.root_outcome = Some(ControlledOutcome::Stopped(defect));
        } else {
            let reason = match err {
                HostError::OutOfMemory { .. } => ExitReason::OutOfMemory,
                HostError::Bug { reason, .. } | HostError::Internal { reason } => {
                    ExitReason::Stopped(reason.to_string())
                }
                HostError::UnimplementedCapability(cap) => {
                    ExitReason::Stopped(format!("unimplemented capability: {}", cap.name()))
                }
            };
            self.terminate_process(pid, reason);
        }
    }

    fn build_proc_defect(
        &self,
        pid: u64,
        reason: String,
        limit_name: Option<&'static str>,
        limit: usize,
        detail: Option<String>,
    ) -> Defect {
        let Some(proc) = self.procs.get(&pid) else {
            return Defect {
                reason,
                limit_name,
                limit,
                detail,
                frames: Vec::new(),
                variables: Vec::new(),
                variables_unavailable: false,
            };
        };
        crate::build_defect_from_stack(
            &self.image.file,
            &proc.stack,
            reason,
            limit_name,
            limit,
            detail,
        )
    }
}

fn build_exit_reason(
    heap: &Heap,
    types: &TypeTable,
    reason_ty: u32,
    reason: &ExitReason,
) -> Result<Value, HeapError> {
    match reason {
        ExitReason::Normal => heap.make_case(types, reason_ty, EXIT_TAG_NORMAL, Vec::new()),
        ExitReason::Stopped(msg) => {
            let text = heap.alloc_text(msg.clone())?;
            heap.make_case(types, reason_ty, EXIT_TAG_STOPPED, vec![text])
        }
        ExitReason::OutOfMemory => heap.make_case(types, reason_ty, EXIT_TAG_OOM, Vec::new()),
        ExitReason::WorkLimit => heap.make_case(types, reason_ty, EXIT_TAG_WORK_LIMIT, Vec::new()),
        ExitReason::Killed => heap.make_case(types, reason_ty, EXIT_TAG_KILLED, Vec::new()),
        ExitReason::SimulatedCrash => {
            heap.make_case(types, reason_ty, EXIT_TAG_SIMULATED_CRASH, Vec::new())
        }
    }
}

#[expect(
    clippy::expect_used,
    reason = "process completing a host operation always has an active call frame"
)]
fn complete_host_op(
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
#[path = "vopr_tests.rs"]
mod vopr_tests;
