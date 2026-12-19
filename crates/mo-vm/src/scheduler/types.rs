use std::collections::{BTreeSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::SyncSender;
use std::time::Instant;

use mo_bytecode::Capability;
use mo_def::HostOpId;
use mo_def::limits::{MO_LIMIT_DEFECT_TEXT_SIZE, MO_LIMIT_PROCESS_MAX_CHILDREN};
use mo_heap::{BudgetLease, ChargedBytes, Heap, HeapBudget, HeapError, Value};
use mo_host::http_server::AcceptedExchange;
use mo_host::{BlockingIoDone, PendingBlockingIo};

use crate::rewind::{InspectedValue, RewindValue, StepSnapshot};
use crate::spawn_seed::{SendWorkerClosureSeed, WorkerClosureSeed};
use crate::upgrade_bridge::DrainOutcome;
use crate::{ControlledOutcome, Limits, VmStack};

static NEXT_BUDGET_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) const SIM_PREEMPT_TICK_US: u64 = 100;
pub(crate) const SIM_JITTER_MIN_REDUCTIONS: u64 = 16;
pub(crate) const SIM_JITTER_SPAN_REDUCTIONS: u64 = 241;
pub(crate) const REAL_CANCEL_POLL_MS: u64 = 5;
pub(crate) const MAX_PENDING_SPAWNS: usize = MO_LIMIT_PROCESS_MAX_CHILDREN as usize;

pub(crate) const SEND_ERR_FULL: u32 = 0;
pub(crate) const SEND_ERR_DEAD: u32 = 1;
pub(crate) const SEND_ERR_TOO_LARGE: u32 = 2;

pub(crate) const RECV_ERR_TIMED_OUT: u32 = 0;
pub(crate) const RECV_ERR_CLOSED: u32 = 1;

pub(crate) const SPAWN_ERR_TOO_MANY_CHILDREN: u32 = 0;
pub(crate) const SPAWN_ERR_TOO_MANY_MAILBOXES: u32 = 1;
pub(crate) const SPAWN_ERR_INVALID_OPTIONS: u32 = 2;
pub(crate) const SPAWN_ERR_SHUTDOWN: u32 = 3;

pub(crate) const PROC_ERR_TOO_MANY_MONITORS: u32 = 0;
pub(crate) const PROC_ERR_TOO_MANY_LINKS: u32 = 1;
pub(crate) const PROC_ERR_INVALID_TIMEOUT: u32 = 2;
pub(crate) const PROC_ERR_NOT_ALIVE: u32 = 3;
pub(crate) const PROC_ERR_NOT_OWNER: u32 = 4;

pub(crate) const SWAP_ERR_NOT_OWNER: u32 = 0;
pub(crate) const SWAP_ERR_ENTRY_NOT_FOUND: u32 = 1;
pub(crate) const SWAP_ERR_SCHEMA_MISMATCH: u32 = 2;
pub(crate) const SWAP_ERR_UNTRANSFERABLE_STATE: u32 = 3;

pub(crate) const EXIT_TAG_NORMAL: u32 = 0;
pub(crate) const EXIT_TAG_STOPPED: u32 = 1;
pub(crate) const EXIT_TAG_OOM: u32 = 2;
pub(crate) const EXIT_TAG_WORK_LIMIT: u32 = 3;
pub(crate) const EXIT_TAG_KILLED: u32 = 4;
pub(crate) const EXIT_TAG_SIMULATED_CRASH: u32 = 5;
pub(crate) const EXIT_TAG_CODE_PURGED: u32 = 6;

pub(crate) const INBOX_TAG_MESSAGE: u32 = 0;
pub(crate) const INBOX_TAG_DOWN: u32 = 1;
pub(crate) const INBOX_TAG_EXIT: u32 = 2;
pub(crate) const INBOX_TAG_CODE_SWAP: u32 = 3;

pub(crate) struct ChildBudget {
    pub(crate) id: u64,
    pub(crate) limit: u32,
    pub(crate) used: AtomicU32,
    parent: Option<Arc<ChildBudget>>,
}

impl ChildBudget {
    pub(crate) fn root() -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_BUDGET_ID.fetch_add(1, Ordering::Relaxed),
            limit: MO_LIMIT_PROCESS_MAX_CHILDREN as u32,
            used: AtomicU32::new(0),
            parent: None,
        })
    }

    pub(crate) fn narrow(self: &Arc<Self>, limit: u32) -> Arc<Self> {
        if limit == self.limit {
            return Arc::clone(self);
        }
        Arc::new(Self {
            id: NEXT_BUDGET_ID.fetch_add(1, Ordering::Relaxed),
            limit,
            used: AtomicU32::new(0),
            parent: Some(Arc::clone(self)),
        })
    }

    pub(crate) fn owns(&self, target: &Self) -> bool {
        let mut cursor = Some(target);
        while let Some(node) = cursor {
            if node.id == self.id {
                return true;
            }
            cursor = node.parent.as_deref();
        }
        false
    }

    pub(crate) fn can_reserve(&self) -> bool {
        let mut cursor = Some(self);
        while let Some(node) = cursor {
            if node.used.load(Ordering::Acquire) >= node.limit {
                return false;
            }
            cursor = node.parent.as_deref();
        }
        true
    }

    pub(crate) fn try_reserve(&self) -> bool {
        let mut reserved: Vec<&Self> = Vec::new();
        let mut cursor = Some(self);
        while let Some(node) = cursor {
            let ok = node
                .used
                .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    (cur < node.limit).then_some(cur + 1)
                })
                .is_ok();
            if !ok {
                for prev in reserved {
                    prev.used.fetch_sub(1, Ordering::AcqRel);
                }
                return false;
            }
            reserved.push(node);
            cursor = node.parent.as_deref();
        }
        true
    }

    pub(crate) fn release(&self) {
        let mut cursor = Some(self);
        while let Some(node) = cursor {
            let _ = node
                .used
                .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    Some(cur.saturating_sub(1))
                });
            cursor = node.parent.as_deref();
        }
    }
}

impl Drop for ChildBudget {
    fn drop(&mut self) {
        let mut cursor = self.parent.take();
        while let Some(arc) = cursor {
            match Arc::try_unwrap(arc) {
                Ok(mut inner) => cursor = inner.parent.take(),
                Err(_) => break,
            }
        }
    }
}

pub(crate) struct ProcessesCap {
    pub(crate) scheduler_id: AtomicU64,
    pub(crate) simulated_seed: Option<u64>,
    pub(crate) budget: Arc<ChildBudget>,
}

pub(crate) fn make_real_processes_capability(heap: &Heap, ty: u32) -> Result<Value, HeapError> {
    heap.alloc_capability(
        Capability::Processes,
        ty,
        Rc::new(Arc::new(ProcessesCap {
            scheduler_id: AtomicU64::new(0),
            simulated_seed: None,
            budget: ChildBudget::root(),
        })),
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
        Rc::new(Arc::new(ProcessesCap {
            scheduler_id: AtomicU64::new(0),
            simulated_seed: Some(seed),
            budget: ChildBudget::root(),
        })),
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
            | HostOpId::ProcessSwap
            | HostOpId::ProcessCodeUpgraded
            | HostOpId::HttpListenerAcceptSpawn
            | HostOpId::HttpServerFakeOpen
            | HostOpId::HttpServerFakeWs
    )
}

pub(crate) fn truncate_exit_text(mut text: String) -> String {
    let max_bytes = MO_LIMIT_DEFECT_TEXT_SIZE as usize;
    if text.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExitReason {
    Normal,
    Stopped(String),
    OutOfMemory,
    WorkLimit,
    Killed,
    SimulatedCrash,
    CodePurged,
}

impl ExitReason {
    pub(crate) fn stopped(msg: impl Into<String>) -> Self {
        Self::Stopped(truncate_exit_text(msg.into()))
    }

    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Normal => "normal".to_string(),
            Self::Stopped(msg) => format!("stopped: {msg}"),
            Self::OutOfMemory => "out of memory".to_string(),
            Self::WorkLimit => "work limit".to_string(),
            Self::Killed => "killed".to_string(),
            Self::SimulatedCrash => "simulated crash".to_string(),
            Self::CodePurged => "code purged".to_string(),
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
    pub(crate) duration_us: i64,
    pub(crate) dest_reg: u32,
    pub(crate) result_ty: u32,
    pub(crate) arg_types: Vec<u32>,
    pub(crate) next_pc: u32,
}

pub(crate) struct BlockingIoSuspend {
    pub(crate) pending: PendingBlockingIo,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) dest_reg: u32,
    pub(crate) next_pc: u32,
}

pub(crate) struct SimCallSuspend {
    pub(crate) target: crate::actor_bridge::AsyncSimTarget,
    pub(crate) descriptor: u32,
    pub(crate) tool: u32,
    pub(crate) tool_name: String,
    pub(crate) encoded_args: Vec<Vec<u8>>,
    pub(crate) dest_reg: u32,
    pub(crate) result_ty: u32,
    pub(crate) next_pc: u32,
    pub(crate) record_boundary: bool,
    pub(crate) arg_types: Vec<u32>,
    pub(crate) recorded_args: Vec<Value>,
}

pub(crate) enum StepOutcome {
    Done(ControlledOutcome),
    Yielded,
    ProcessOp(ProcessOpRequest),
    ClockSleep(ClockSleepRequest),
    BlockingIo(BlockingIoSuspend),
    SimCall(SimCallSuspend),
}

pub(crate) struct IoCompletion {
    pub(crate) pid: u64,
    pub(crate) io_id: u64,
    pub(crate) done: BlockingIoDone,
}

pub(crate) struct SimCompletion {
    pub(crate) pid: u64,
    pub(crate) call_id: u64,
    pub(crate) reply: crate::actor_bridge::ActorCallReply,
}

pub(crate) struct SimFlightToken {
    counter: Arc<AtomicUsize>,
    released: AtomicBool,
}

impl SimFlightToken {
    pub(crate) fn acquire(counter: &Arc<AtomicUsize>) -> Arc<Self> {
        counter.fetch_add(1, Ordering::SeqCst);
        Arc::new(Self {
            counter: Arc::clone(counter),
            released: AtomicBool::new(false),
        })
    }

    pub(crate) fn release(&self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            self.counter.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

pub(crate) struct ChargedExitReason {
    pub(crate) reason: ExitReason,
    lease: Option<BudgetLease>,
}

impl ChargedExitReason {
    pub(crate) fn charge(budget: &HeapBudget, reason: ExitReason) -> Self {
        match reason {
            ExitReason::Stopped(msg) if !msg.is_empty() => {
                match BudgetLease::acquire(budget, msg.len()) {
                    Ok(lease) => Self {
                        reason: ExitReason::Stopped(msg),
                        lease: Some(lease),
                    },
                    Err(_) => Self {
                        reason: ExitReason::Stopped(String::new()),
                        lease: None,
                    },
                }
            }
            other => Self {
                reason: other,
                lease: None,
            },
        }
    }

    pub(crate) fn charged_bytes(&self) -> usize {
        self.lease.as_ref().map_or(0, BudgetLease::bytes)
    }
}

pub(crate) enum SignalKind {
    Down {
        monitor_id: u64,
        target_pid: u64,
        reason: ChargedExitReason,
    },
    Exit {
        from_pid: u64,
        reason: ChargedExitReason,
    },
    CodeSwap,
}

pub(crate) enum MessageEncoding {
    SameGen(ChargedBytes),
    CrossGen(ChargedBytes),
}

impl MessageEncoding {
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::SameGen(b) | Self::CrossGen(b) => b.as_slice(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.as_slice().len()
    }

    pub(crate) fn try_clone(&self) -> Result<Self, HeapError> {
        match self {
            Self::SameGen(b) => b.try_clone().map(Self::SameGen),
            Self::CrossGen(b) => b.try_clone().map(Self::CrossGen),
        }
    }
}

pub(crate) enum MailboxEntry {
    Data { sender: u64, bytes: MessageEncoding },
    Signal(SignalKind),
}

impl MailboxEntry {
    pub(crate) fn origin_pid(&self) -> u64 {
        match self {
            Self::Data { sender, .. } => *sender,
            Self::Signal(SignalKind::Down { target_pid, .. }) => *target_pid,
            Self::Signal(SignalKind::Exit { from_pid, .. }) => *from_pid,
            Self::Signal(SignalKind::CodeSwap) => 0,
        }
    }
}

pub(crate) struct SendWaiter {
    pub(crate) waiter_id: u64,
    pub(crate) sender_pid: u64,
    pub(crate) bytes: MessageEncoding,
    pub(crate) dest_reg: u32,
    pub(crate) result_ty: u32,
    pub(crate) next_pc: u32,
    pub(crate) timer_id: u64,
}

pub(crate) struct RecvWaiter {
    pub(crate) want_signals: bool,
    pub(crate) dest_reg: u32,
    pub(crate) result_ty: u32,
    pub(crate) next_pc: u32,
    pub(crate) timer_id: u64,
}

pub(crate) struct MailboxSlot {
    pub(crate) owner_pid: u64,
    pub(crate) generation: u64,
    pub(crate) msg_ty: u32,
    pub(crate) capacity: usize,
    pub(crate) queue: VecDeque<MailboxEntry>,
    pub(crate) data_count: usize,
    pub(crate) signal_count: usize,
    pub(crate) closed: Arc<AtomicBool>,
    pub(crate) send_waiters: VecDeque<SendWaiter>,
    pub(crate) recv_waiter: Option<RecvWaiter>,
    pub(crate) attached_monitors: BTreeSet<u64>,
}

pub(crate) struct MonitorEntry {
    pub(crate) watcher_pid: u64,
    pub(crate) dest_mailbox_id: u64,
    pub(crate) target_pid: u64,
}

pub(crate) struct StopWaiter {
    pub(crate) caller_pid: u64,
    pub(crate) dest_reg: u32,
    pub(crate) result_ty: u32,
    pub(crate) next_pc: u32,
    pub(crate) timer_id: u64,
}

pub(crate) struct PendingDrain {
    pub(crate) deadline: Instant,
    pub(crate) force_purge: bool,
    pub(crate) reply: SyncSender<Result<DrainOutcome, Vec<u64>>>,
}

pub(crate) enum MetaWait {
    None,
    Receive {
        mailbox_id: u64,
        timer_id: u64,
    },
    SendWait {
        mailbox_id: u64,
        waiter_id: u64,
        timer_id: u64,
    },
    Stopping {
        target_pid: u64,
        timer_id: u64,
    },
}

pub(crate) struct ProcMeta {
    pub(crate) generation: u64,
    pub(crate) owner_worker: Option<usize>,
    pub(crate) wait: MetaWait,
    pub(crate) owned_mailboxes: Vec<u64>,
    pub(crate) trap_exits_mailboxes: Vec<u64>,
    pub(crate) links: BTreeSet<u64>,
    pub(crate) outgoing_monitors: BTreeSet<u64>,
    pub(crate) incoming_monitors: BTreeSet<u64>,
    pub(crate) stop_waiters: Vec<StopWaiter>,
    pub(crate) budget: Option<Arc<ChildBudget>>,
    pub(crate) pending_events: VecDeque<WorkerEvent>,
}

impl ProcMeta {
    pub(crate) fn new(
        generation: u64,
        owner_worker: Option<usize>,
        owned_mailboxes: Vec<u64>,
        links: BTreeSet<u64>,
        budget: Option<Arc<ChildBudget>>,
    ) -> Self {
        Self {
            generation,
            owner_worker,
            wait: MetaWait::None,
            owned_mailboxes,
            trap_exits_mailboxes: Vec::new(),
            links,
            outgoing_monitors: BTreeSet::new(),
            incoming_monitors: BTreeSet::new(),
            stop_waiters: Vec::new(),
            budget,
            pending_events: VecDeque::new(),
        }
    }

    pub(crate) fn active_trap_mailbox(&self) -> Option<u64> {
        self.trap_exits_mailboxes.last().copied()
    }
}

pub(crate) enum WorkerEvent {
    WakeReceive {
        pid: u64,
        mailbox_id: u64,
        want_signals: bool,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        timer_id: u64,
    },
    ReceiveClosed {
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        timer_id: u64,
    },
    SendWaitDone {
        pid: u64,
        waiter_id: u64,
        timer_id: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        ok: bool,
    },
    StopWaitDone {
        pid: u64,
        timer_id: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
    },
    DropLocalProc {
        pid: u64,
    },
    RootKilled {
        reason: String,
    },
    WorkExhausted,
    IoComplete(IoCompletion),
    SimComplete(SimCompletion),
    SyncCodeServer,
    ReclaimOld,
    FlushAndAck {
        epoch: u64,
    },
}

pub(crate) enum SpawnKind {
    Process {
        mailbox_id: u64,
        closed: Arc<AtomicBool>,
        seed: Option<SendWorkerClosureSeed>,
    },
    HttpExchange {
        accepted: AcceptedExchange,
        seed: Option<SendWorkerClosureSeed>,
    },
}

pub(crate) struct SpawnJob {
    pub(crate) pid: u64,
    pub(crate) generation: u64,
    pub(crate) child_heap_limit: usize,
    pub(crate) seed_lease: Option<BudgetLease>,
    pub(crate) kind: SpawnKind,
}

pub(crate) enum ChildSeed {
    Local(WorkerClosureSeed),
    Send(SendWorkerClosureSeed),
}

pub(crate) enum ChildArg {
    Mailbox {
        child_pid: u64,
        mailbox_id: u64,
        closed: Arc<AtomicBool>,
    },
    HttpExchange(AcceptedExchange),
}

pub(crate) enum TimerEvent {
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
        dest_reg: u32,
        next_pc: u32,
    },
    StopEscalation {
        target_pid: u64,
    },
    HttpWaitTimeout {
        pid: u64,
        waiter_id: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
    },
    HttpCapacityBackoff {
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        arg_types: Vec<u32>,
        recorded_args: Vec<Value>,
    },
    SimCallTimeout {
        pid: u64,
        call_id: u64,
    },
}

pub(crate) enum FakeHttpOp {
    AcceptSpawn {
        listener: Value,
        budget: Arc<ChildBudget>,
        seed: Option<WorkerClosureSeed>,
        child_heap_limit: usize,
        result_ty: u32,
    },
    FakeOpen {
        waiter: mo_host::http_server::FakeOpenWaiter,
        result_ty: u32,
    },
    FakeWs {
        waiter: mo_host::http_server::FakeWsWaiter,
        result_ty: u32,
    },
    BodyReaderNext {
        reader: Value,
        max_bytes: usize,
        result_ty: u32,
    },
    WsReceive {
        ws: Value,
        result_ty: u32,
    },
}

pub(crate) enum LocalWait {
    Receive {
        timer_id: u64,
    },
    SendWait {
        waiter_id: u64,
        timer_id: u64,
    },
    Sleep {
        timer_id: u64,
    },
    Stopping {
        timer_id: u64,
    },
    HostIo {
        io_id: u64,
        pending: Box<PendingBlockingIo>,
        cancel: Arc<AtomicBool>,
        dest_reg: u32,
        next_pc: u32,
    },
    HttpAccept {
        io_id: u64,
        cancel: Arc<AtomicBool>,
        upgrade_wake: Arc<AtomicBool>,
        budget: Arc<ChildBudget>,
        seed: Option<WorkerClosureSeed>,
        child_heap_limit: usize,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        arg_types: Vec<u32>,
        recorded_args: Vec<Value>,
    },
    HttpBackoff {
        timer_id: u64,
    },
    HttpFake {
        waiter_id: u64,
        timer_id: u64,
        op: Box<FakeHttpOp>,
        dest_reg: u32,
        next_pc: u32,
    },
    SimCall {
        call_id: u64,
        timer_id: u64,
        cancel: Arc<AtomicBool>,
        flight: Arc<SimFlightToken>,
        descriptor: u32,
        tool: u32,
        tool_name: String,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        record_boundary: bool,
        arg_types: Vec<u32>,
        recorded_args: Vec<Value>,
    },
}

pub(crate) enum LocalProcState {
    Runnable,
    CompletingReceive {
        mailbox_id: u64,
        want_signals: bool,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
    },
    Waiting(LocalWait),
}

pub(crate) enum ProcHeap<'a> {
    Borrowed(&'a Heap),
    Owned(Heap),
}

impl ProcHeap<'_> {
    pub(crate) fn as_heap(&self) -> &Heap {
        match self {
            Self::Borrowed(h) => h,
            Self::Owned(h) => h,
        }
    }
}

pub(crate) struct LocalProc<'a> {
    pub(crate) generation: u64,
    pub(crate) heap: ProcHeap<'a>,
    pub(crate) limits: Limits,
    pub(crate) stack: VmStack,
    pub(crate) stack_bytes: usize,
    pub(crate) state: LocalProcState,
}

pub(crate) struct RewindTarget {
    pub(crate) step: u64,
    pub(crate) inspect: Option<(String, Option<String>)>,
}

pub(crate) struct RewindCapture {
    pub(crate) snapshot: StepSnapshot,
    pub(crate) inspected: Option<InspectedValue>,
    pub(crate) value: Option<RewindValue>,
}

fn assert_send<T: Send>() {}

const _: fn() = || {
    assert_send::<SpawnJob>();
    assert_send::<WorkerEvent>();
    assert_send::<MailboxSlot>();
    assert_send::<ProcMeta>();
};
