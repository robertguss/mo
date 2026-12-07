use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use mo_bytecode::{BytecodeFile, Capability};
use mo_def::HostOpId;
use mo_def::limits::{
    MO_LIMIT_PROCESS_EXIT_HISTORY, MO_LIMIT_PROCESS_IO_WORKERS, MO_LIMIT_PROCESS_MAILBOX_SIGNALS,
    MO_LIMIT_PROCESS_MAX_CHILDREN, MO_LIMIT_PROCESS_MAX_LINKS, MO_LIMIT_PROCESS_MAX_MAILBOX,
    MO_LIMIT_PROCESS_MAX_MAILBOXES, MO_LIMIT_PROCESS_MAX_MONITORS, MO_LIMIT_PROCESS_MAX_MSG_BYTES,
    MO_LIMIT_PROCESS_REDUCTIONS, MO_LIMIT_SCHEDULER_SPAWN_QUEUE,
};
use mo_heap::saved::{SavedError, encode_message, encode_process_message};
use mo_heap::{Heap, HeapError, HeapObj, MailboxHandle, ProcessPid, Value};
use mo_host::http_server::{
    AcceptedExchange, HttpServerErr, alloc_accepted_exchange, is_fake_listener, make_http_err,
    prepare_real_accept,
};
use mo_host::{
    BlockingIoDone, BlockingIoWork, HostContext, HostError, IoPool, PendingBlockingIo, WorkerHost,
    clock_advance_fake, clock_sleep_validate, finish_blocking_io,
};

use crate::code_server::{CodeGeneration, CodeServer, SharedCodeGen, resolve_swap_entry_name};
use crate::spawn_seed::{SendWorkerClosureSeed, SpawnSeedError, WorkerClosureSeed};
use crate::swap_state::{
    RetainedMailbox, SwapStateCtx, SwapStateError, verify_message_schema_equal,
};
use crate::upgrade_bridge::{CodeUpgradeReceiver, DrainOutcome, UpgradeCommand};
use crate::{
    ControlledOutcome, Defect, ExecCtx, Globals, Image, Limits, RegState, VmStack,
    build_defect_from_stack, frame_size_bytes,
};

use super::mailbox::{
    commit_mailbox_transcode, decode_received_entry, validate_mailbox_transcode,
};
use super::types::{
    BlockingIoSuspend, ChildBudget, ClockSleepRequest, ExitReason, IoCompletion, MailboxEntry,
    MessageEncoding, MonitorEntry, PROC_ERR_INVALID_TIMEOUT, PROC_ERR_NOT_ALIVE,
    PROC_ERR_NOT_OWNER, PROC_ERR_TOO_MANY_LINKS, PROC_ERR_TOO_MANY_MONITORS, ProcHeap,
    ProcessOpRequest, ProcessVm, ProcessesCap, REAL_CANCEL_POLL_MS, RECV_ERR_CLOSED,
    RECV_ERR_TIMED_OUT, RecvWaiter, SEND_ERR_DEAD, SEND_ERR_FULL, SEND_ERR_TOO_LARGE,
    SPAWN_ERR_INVALID_OPTIONS, SPAWN_ERR_SHUTDOWN, SPAWN_ERR_TOO_MANY_CHILDREN,
    SPAWN_ERR_TOO_MANY_MAILBOXES, SWAP_ERR_ENTRY_NOT_FOUND, SWAP_ERR_NOT_OWNER,
    SWAP_ERR_SCHEMA_MISMATCH, SWAP_ERR_UNTRANSFERABLE_STATE, SendWaiter, SignalKind, StepOutcome,
    StopWaiter,
};
use super::{PendingDrain, Scheduler};

enum SpawnKind {
    Process {
        mailbox_id: u64,
        seed: Option<SendWorkerClosureSeed>,
    },
    HttpExchange {
        accepted: AcceptedExchange,
        seed: Option<SendWorkerClosureSeed>,
    },
}

struct SpawnJob {
    pid: u64,
    generation: u64,
    child_heap_limit: usize,
    kind: SpawnKind,
}

enum WorkerEvent {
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
    IoComplete(IoCompletion),
    SyncCodeServer,
    ReclaimOld,
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<SpawnJob>();
    assert_send::<WorkerEvent>();
};

#[derive(Default)]
struct WakeState {
    woken: bool,
    events: VecDeque<WorkerEvent>,
}

struct WorkerWake {
    mu: Mutex<WakeState>,
    cv: Condvar,
}

impl WorkerWake {
    fn new() -> Self {
        Self {
            mu: Mutex::new(WakeState::default()),
            cv: Condvar::new(),
        }
    }

    fn push(&self, ev: WorkerEvent) {
        let mut g = self.mu.lock().unwrap_or_else(PoisonError::into_inner);
        g.events.push_back(ev);
        g.woken = true;
        drop(g);
        self.cv.notify_one();
    }

    fn nudge(&self) {
        let mut g = self.mu.lock().unwrap_or_else(PoisonError::into_inner);
        g.woken = true;
        drop(g);
        self.cv.notify_one();
    }

    fn drain(&self, out: &mut Vec<WorkerEvent>) {
        let mut g = self.mu.lock().unwrap_or_else(PoisonError::into_inner);
        out.extend(g.events.drain(..));
        g.woken = false;
    }

    fn wait(&self, timeout: Option<Duration>) {
        let mut g = self.mu.lock().unwrap_or_else(PoisonError::into_inner);
        if !g.woken && g.events.is_empty() {
            g = match timeout {
                Some(t) if !t.is_zero() => {
                    self.cv
                        .wait_timeout(g, t)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                Some(_) => g,
                None => self.cv.wait(g).unwrap_or_else(PoisonError::into_inner),
            };
        }
        g.woken = false;
    }
}

enum MetaWait {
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

struct ProcMeta {
    generation: u64,
    code_swap_pending: bool,
    owner_worker: Option<usize>,
    owned_mailboxes: Vec<u64>,
    trap_exits_mailboxes: Vec<u64>,
    links: BTreeSet<u64>,
    outgoing_monitors: BTreeSet<u64>,
    incoming_monitors: BTreeSet<u64>,
    stop_waiters: Vec<StopWaiter>,
    budget: Option<Arc<ChildBudget>>,
    wait: MetaWait,
    pending_events: VecDeque<WorkerEvent>,
}

impl ProcMeta {
    fn active_trap_mailbox(&self) -> Option<u64> {
        self.trap_exits_mailboxes.last().copied()
    }
}

struct SharedMailbox {
    owner_pid: u64,
    generation: u64,
    msg_ty: u32,
    capacity: usize,
    queue: VecDeque<MailboxEntry>,
    data_count: usize,
    signal_count: usize,
    send_waiters: VecDeque<SendWaiter>,
    recv_waiter: Option<RecvWaiter>,
    attached_monitors: BTreeSet<u64>,
}

struct CoordState {
    current_gen: Arc<SharedCodeGen>,
    old_gen: Option<Arc<SharedCodeGen>>,
    old_process_count: usize,
    pending_drain: Option<PendingDrain>,
    procs: HashMap<u64, ProcMeta>,
    mailboxes: HashMap<u64, SharedMailbox>,
    monitors: HashMap<u64, MonitorEntry>,
    last_exit_reasons: HashMap<u64, ExitReason>,
    exit_history_order: VecDeque<u64>,
    bound_caps: Vec<Arc<ProcessesCap>>,
    live_children: usize,
    next_pid: u64,
    next_mailbox_id: u64,
    next_monitor_id: u64,
    next_timer_id: u64,
    next_waiter_id: u64,
    next_io_id: u64,
    worker_idle: Vec<bool>,
    busy_workers: usize,
    total_timers: usize,
    total_in_flight_io: usize,
}

impl CoordState {
    fn release_old_process_slot(
        &mut self,
        wakes: &mut Vec<(usize, WorkerEvent)>,
        worker_count: usize,
    ) {
        self.old_process_count = self.old_process_count.saturating_sub(1);
        if self.old_process_count == 0 {
            self.old_gen = None;
            for wid in 0..worker_count {
                wakes.push((wid, WorkerEvent::ReclaimOld));
            }
            if let Some(drain) = self.pending_drain.take() {
                let _ = drain.reply.send(Ok(DrainOutcome::Drained));
            }
        }
    }

    fn pinned_old_pids(&self) -> Vec<u64> {
        let cur = self.current_gen.id;
        let mut pids: Vec<u64> = self
            .procs
            .iter()
            .filter(|(_, p)| p.generation != cur)
            .map(|(&pid, _)| pid)
            .collect();
        pids.sort_unstable();
        pids
    }
    fn track_bound_cap(&mut self, cap: &Arc<ProcessesCap>) {
        let ptr = Arc::as_ptr(cap);
        if !self.bound_caps.iter().any(|c| Arc::as_ptr(c) == ptr) {
            self.bound_caps.push(Arc::clone(cap));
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

    fn queue_event(&mut self, wakes: &mut Vec<(usize, WorkerEvent)>, pid: u64, ev: WorkerEvent) {
        if let Some(meta) = self.procs.get_mut(&pid) {
            if let Some(w) = meta.owner_worker {
                wakes.push((w, ev));
            } else {
                meta.pending_events.push_back(ev);
            }
        }
    }

    fn close_mailbox(&mut self, wakes: &mut Vec<(usize, WorkerEvent)>, mailbox_id: u64) {
        let Some(mut slot) = self.mailboxes.remove(&mailbox_id) else {
            return;
        };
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
        if let Some(owner) = self.procs.get_mut(&slot.owner_pid) {
            owner.owned_mailboxes.retain(|&id| id != mailbox_id);
            owner.trap_exits_mailboxes.retain(|&id| id != mailbox_id);
        }
        if let Some(waiter) = slot.recv_waiter.take() {
            if let Some(owner) = self.procs.get_mut(&slot.owner_pid)
                && matches!(owner.wait, MetaWait::Receive { timer_id, .. } if timer_id == waiter.timer_id)
            {
                owner.wait = MetaWait::None;
            }
            self.queue_event(
                wakes,
                slot.owner_pid,
                WorkerEvent::ReceiveClosed {
                    pid: slot.owner_pid,
                    dest_reg: waiter.dest_reg,
                    result_ty: waiter.result_ty,
                    next_pc: waiter.next_pc,
                    timer_id: waiter.timer_id,
                },
            );
        }
        for waiter in slot.send_waiters.drain(..) {
            if let Some(sender) = self.procs.get_mut(&waiter.sender_pid)
                && matches!(sender.wait, MetaWait::SendWait { waiter_id, .. } if waiter_id == waiter.waiter_id)
            {
                sender.wait = MetaWait::None;
            }
            self.queue_event(
                wakes,
                waiter.sender_pid,
                WorkerEvent::SendWaitDone {
                    pid: waiter.sender_pid,
                    waiter_id: waiter.waiter_id,
                    timer_id: waiter.timer_id,
                    dest_reg: waiter.dest_reg,
                    result_ty: waiter.result_ty,
                    next_pc: waiter.next_pc,
                    ok: false,
                },
            );
        }
    }

    fn try_enqueue_signal(
        &mut self,
        wakes: &mut Vec<(usize, WorkerEvent)>,
        mailbox_id: u64,
        signal: SignalKind,
    ) -> Result<(), u64> {
        let Some(slot) = self.mailboxes.get_mut(&mailbox_id) else {
            return Ok(());
        };
        if slot.signal_count >= MO_LIMIT_PROCESS_MAILBOX_SIGNALS as usize {
            return Err(slot.owner_pid);
        }
        slot.queue.push_back(MailboxEntry::Signal(signal));
        slot.signal_count += 1;
        let owner_pid = slot.owner_pid;
        let wake = if slot.recv_waiter.as_ref().is_some_and(|w| w.want_signals) {
            slot.recv_waiter.take()
        } else {
            None
        };
        if let Some(waiter) = wake {
            if let Some(owner) = self.procs.get_mut(&owner_pid)
                && matches!(owner.wait, MetaWait::Receive { timer_id, .. } if timer_id == waiter.timer_id)
            {
                owner.wait = MetaWait::None;
            }
            self.queue_event(
                wakes,
                owner_pid,
                WorkerEvent::WakeReceive {
                    pid: owner_pid,
                    mailbox_id,
                    want_signals: waiter.want_signals,
                    dest_reg: waiter.dest_reg,
                    result_ty: waiter.result_ty,
                    next_pc: waiter.next_pc,
                    timer_id: waiter.timer_id,
                },
            );
        }
        Ok(())
    }

    fn enqueue_data(
        &mut self,
        wakes: &mut Vec<(usize, WorkerEvent)>,
        mailbox_id: u64,
        sender_pid: u64,
        bytes: MessageEncoding,
    ) {
        let Some(slot) = self.mailboxes.get_mut(&mailbox_id) else {
            return;
        };
        slot.queue.push_back(MailboxEntry::Data {
            sender: sender_pid,
            bytes,
        });
        slot.data_count += 1;
        let owner_pid = slot.owner_pid;
        let wake = slot.recv_waiter.take();
        if let Some(waiter) = wake {
            if let Some(owner) = self.procs.get_mut(&owner_pid)
                && matches!(owner.wait, MetaWait::Receive { timer_id, .. } if timer_id == waiter.timer_id)
            {
                owner.wait = MetaWait::None;
            }
            self.queue_event(
                wakes,
                owner_pid,
                WorkerEvent::WakeReceive {
                    pid: owner_pid,
                    mailbox_id,
                    want_signals: waiter.want_signals,
                    dest_reg: waiter.dest_reg,
                    result_ty: waiter.result_ty,
                    next_pc: waiter.next_pc,
                    timer_id: waiter.timer_id,
                },
            );
        }
    }

    fn drain_send_waiters(&mut self, wakes: &mut Vec<(usize, WorkerEvent)>, mailbox_id: u64) {
        loop {
            let next_waiter = match self.mailboxes.get_mut(&mailbox_id) {
                Some(slot) if slot.data_count < slot.capacity => slot.send_waiters.pop_front(),
                _ => None,
            };
            let Some(waiter) = next_waiter else {
                break;
            };
            let still_waiting = self.procs.get(&waiter.sender_pid).is_some_and(|p| {
                matches!(
                    p.wait,
                    MetaWait::SendWait {
                        waiter_id,
                        timer_id,
                        ..
                    } if waiter_id == waiter.waiter_id && timer_id == waiter.timer_id
                )
            });
            if !still_waiting {
                continue;
            }
            if let Some(sender) = self.procs.get_mut(&waiter.sender_pid) {
                sender.wait = MetaWait::None;
            }
            self.enqueue_data(wakes, mailbox_id, waiter.sender_pid, waiter.bytes);
            self.queue_event(
                wakes,
                waiter.sender_pid,
                WorkerEvent::SendWaitDone {
                    pid: waiter.sender_pid,
                    waiter_id: waiter.waiter_id,
                    timer_id: waiter.timer_id,
                    dest_reg: waiter.dest_reg,
                    result_ty: waiter.result_ty,
                    next_pc: waiter.next_pc,
                    ok: true,
                },
            );
        }
    }

    fn cancel_meta_wait(&mut self, pid: u64, wait: MetaWait) {
        match wait {
            MetaWait::None => {}
            MetaWait::Receive {
                mailbox_id,
                timer_id,
            } => {
                if let Some(slot) = self.mailboxes.get_mut(&mailbox_id)
                    && slot
                        .recv_waiter
                        .as_ref()
                        .is_some_and(|w| w.timer_id == timer_id)
                {
                    slot.recv_waiter = None;
                }
            }
            MetaWait::SendWait {
                mailbox_id,
                waiter_id,
                ..
            } => {
                if let Some(slot) = self.mailboxes.get_mut(&mailbox_id) {
                    slot.send_waiters.retain(|w| w.waiter_id != waiter_id);
                }
            }
            MetaWait::Stopping {
                target_pid,
                timer_id,
            } => {
                if let Some(target) = self.procs.get_mut(&target_pid) {
                    target
                        .stop_waiters
                        .retain(|w| !(w.caller_pid == pid && w.timer_id == timer_id));
                }
            }
        }
    }

    fn terminate_process(
        &mut self,
        wakes: &mut Vec<(usize, WorkerEvent)>,
        initial_pid: u64,
        initial_reason: ExitReason,
        worker_count: usize,
    ) {
        let mut queue = VecDeque::new();
        queue.push_back((initial_pid, initial_reason));
        while let Some((dead_pid, reason)) = queue.pop_front() {
            if dead_pid == 0 {
                wakes.push((
                    0,
                    WorkerEvent::RootKilled {
                        reason: format!("linked process exited: {}", reason.describe()),
                    },
                ));
                continue;
            }
            let Some(mut dead) = self.procs.remove(&dead_pid) else {
                continue;
            };
            let dead_gen = dead.generation;
            self.record_exit_reason(dead_pid, reason.clone());
            self.live_children = self.live_children.saturating_sub(1);
            if let Some(budget) = dead.budget.take() {
                budget.release();
            }
            if let Some(w) = dead.owner_worker {
                wakes.push((w, WorkerEvent::DropLocalProc { pid: dead_pid }));
            }
            let prev_wait = std::mem::replace(&mut dead.wait, MetaWait::None);
            self.cancel_meta_wait(dead_pid, prev_wait);

            for mbox_id in std::mem::take(&mut dead.owned_mailboxes) {
                self.close_mailbox(wakes, mbox_id);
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
                        wakes,
                        entry.dest_mailbox_id,
                        SignalKind::Down {
                            monitor_id: mon_id,
                            target_pid: dead_pid,
                            reason: reason.clone(),
                        },
                    ) {
                        self.enqueue_overflow_victim(wakes, &mut queue, overflow_pid);
                    }
                }
            }
            for waiter in dead.stop_waiters.drain(..) {
                let waiting = self.procs.get(&waiter.caller_pid).is_some_and(|p| {
                    matches!(
                        p.wait,
                        MetaWait::Stopping { timer_id, .. } if timer_id == waiter.timer_id
                    )
                });
                if waiting {
                    if let Some(caller) = self.procs.get_mut(&waiter.caller_pid) {
                        caller.wait = MetaWait::None;
                    }
                    self.queue_event(
                        wakes,
                        waiter.caller_pid,
                        WorkerEvent::StopWaitDone {
                            pid: waiter.caller_pid,
                            timer_id: waiter.timer_id,
                            dest_reg: waiter.dest_reg,
                            result_ty: waiter.result_ty,
                            next_pc: waiter.next_pc,
                        },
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
                        wakes,
                        mbox_id,
                        SignalKind::Exit {
                            from_pid: dead_pid,
                            reason: reason.clone(),
                        },
                    ) {
                        self.enqueue_overflow_victim(wakes, &mut queue, overflow_pid);
                    }
                } else if reason != ExitReason::Normal {
                    queue.push_back((linked_pid, reason.clone()));
                }
            }
            if dead_gen != self.current_gen.id {
                self.release_old_process_slot(wakes, worker_count);
            }
        }
    }

    fn enqueue_overflow_victim(
        &mut self,
        wakes: &mut Vec<(usize, WorkerEvent)>,
        queue: &mut VecDeque<(u64, ExitReason)>,
        overflow_pid: u64,
    ) {
        if overflow_pid == 0 {
            wakes.push((
                0,
                WorkerEvent::RootKilled {
                    reason: "mailbox signal queue limit exceeded".to_string(),
                },
            ));
        } else {
            queue.push_back((overflow_pid, ExitReason::OutOfMemory));
        }
    }
}

struct Hub {
    scheduler_id: u64,
    worker_count: usize,
    root_limits: Limits,
    root_hash_key: [u64; 2],
    start: Instant,
    state: Mutex<CoordState>,
    spawn_deques: Vec<Mutex<VecDeque<SpawnJob>>>,
    pending_spawns: AtomicUsize,
    pending_events: Arc<AtomicUsize>,
    total_steps: AtomicU64,
    next_spawn_rr: AtomicUsize,
    idle_mask: AtomicU64,
    shutdown: AtomicBool,
    cancel: Arc<AtomicBool>,
    wakes: Arc<Vec<WorkerWake>>,
    io_pool: Mutex<Option<IoPool>>,
}

impl Hub {
    fn now_us(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    fn deliver_wakes(&self, wakes: Vec<(usize, WorkerEvent)>) {
        for (worker_id, ev) in wakes {
            self.pending_events.fetch_add(1, Ordering::AcqRel);
            self.wakes[worker_id].push(ev);
        }
    }

    fn try_reserve_spawn_slot(&self) -> bool {
        let mut cur = self.pending_spawns.load(Ordering::Acquire);
        loop {
            if cur >= MO_LIMIT_SCHEDULER_SPAWN_QUEUE as usize {
                return false;
            }
            match self.pending_spawns.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(next) => cur = next,
            }
        }
    }

    fn release_spawn_slot(&self) {
        self.pending_spawns.fetch_sub(1, Ordering::AcqRel);
    }

    fn push_spawn_job_reserved(&self, job: SpawnJob) {
        let target = self.next_spawn_rr.fetch_add(1, Ordering::Relaxed) % self.worker_count;
        let mut q = self.spawn_deques[target]
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        q.push_back(job);
        drop(q);
        std::sync::atomic::fence(Ordering::SeqCst);
        let mask = self.idle_mask.load(Ordering::SeqCst);
        let wake_id = if target < 64 && (mask & (1u64 << target)) != 0 {
            target
        } else if mask != 0 {
            (mask.trailing_zeros() as usize).min(self.worker_count - 1)
        } else {
            target
        };
        self.wakes[wake_id].nudge();
    }

    fn steal_spawn_job(&self, worker_id: usize) -> Option<SpawnJob> {
        if self.pending_spawns.load(Ordering::Acquire) == 0 {
            return None;
        }
        {
            let mut q = self.spawn_deques[worker_id]
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(job) = q.pop_front() {
                self.pending_spawns.fetch_sub(1, Ordering::AcqRel);
                return Some(job);
            }
        }
        for offset in 1..self.worker_count {
            let victim = (worker_id + offset) % self.worker_count;
            let mut q = self.spawn_deques[victim]
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(job) = q.pop_back() {
                self.pending_spawns.fetch_sub(1, Ordering::AcqRel);
                return Some(job);
            }
        }
        None
    }

    fn submit_io(&self, worker_id: usize, pid: u64, io_id: u64, work: BlockingIoWork) {
        {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.total_in_flight_io += 1;
        }
        let pending_events = Arc::clone(&self.pending_events);
        let wakes = Arc::clone(&self.wakes);
        let fallback = {
            let mut pool_guard = self.io_pool.lock().unwrap_or_else(PoisonError::into_inner);
            let pool =
                pool_guard.get_or_insert_with(|| IoPool::new(MO_LIMIT_PROCESS_IO_WORKERS as usize));
            pool.try_submit_blocking(work, move |done| {
                pending_events.fetch_add(1, Ordering::AcqRel);
                wakes[worker_id].push(WorkerEvent::IoComplete(IoCompletion { pid, io_id, done }));
            })
            .err()
        };
        if let Some(run_fallback) = fallback {
            run_fallback();
        }
    }
}

enum LocalTimerEvent {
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
    HttpCapacityBackoff {
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
    },
}

enum LocalWait {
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
        budget: Arc<ChildBudget>,
        seed: Option<WorkerClosureSeed>,
        child_heap_limit: usize,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
    },
    HttpBackoff {
        timer_id: u64,
    },
}

enum LocalProcState {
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

struct LocalProc<'a> {
    generation: u64,
    heap: ProcHeap<'a>,
    limits: Limits,
    stack: VmStack,
    stack_bytes: usize,
    state: LocalProcState,
}

struct WorkerRuntime<'a, 'k, 'f> {
    worker_id: usize,
    hub: Arc<Hub>,
    code_server: CodeServer<'a>,
    upgrade_rx: Option<CodeUpgradeReceiver>,
    host: &'a mut HostContext,
    keep_running: Option<&'k mut (dyn FnMut() -> bool + 'f)>,
    procs: HashMap<u64, LocalProc<'a>>,
    ready: VecDeque<u64>,
    dropped_mailboxes: Rc<RefCell<Vec<u64>>>,
    timers: BTreeMap<(u64, u64), LocalTimerEvent>,
    timer_deadlines: HashMap<u64, u64>,
    root_outcome: Option<ControlledOutcome>,
    idle_marked: bool,
}

impl<'a> WorkerRuntime<'a, '_, '_> {
    fn image_for_gen(&self, gen_id: u64) -> &Image {
        self.code_server
            .get(gen_id)
            .unwrap_or_else(|| self.code_server.current())
            .image()
    }

    fn file_for_gen(&self, gen_id: u64) -> &BytecodeFile {
        self.image_for_gen(gen_id).file()
    }

    fn sync_code_server(&mut self) {
        let (cur_shared, old_shared) = {
            let st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (Arc::clone(&st.current_gen), st.old_gen.clone())
        };
        if self.code_server.current_id() == cur_shared.id {
            if old_shared.is_none() && self.code_server.has_old() {
                self.code_server.reclaim_old();
            }
            return;
        }
        let Ok(cur_img) = Image::init_worker(
            Arc::clone(&cur_shared.file),
            Arc::clone(&cur_shared.decoded),
            self.hub.root_limits,
        ) else {
            return;
        };
        let new_cur = CodeGeneration::from_shared(&cur_shared, cur_img);
        let new_old = old_shared.and_then(|old_s| {
            if self.code_server.current_id() == old_s.id {
                Some(self.code_server.current().clone_shallow())
            } else {
                Image::init_worker(
                    Arc::clone(&old_s.file),
                    Arc::clone(&old_s.decoded),
                    self.hub.root_limits,
                )
                .ok()
                .map(|img| CodeGeneration::from_shared(&old_s, img))
            }
        });
        self.code_server.replace_slots(new_cur, new_old);
    }

    fn set_busy(&mut self) {
        if self.idle_marked {
            if self.worker_id < 64 {
                self.hub
                    .idle_mask
                    .fetch_and(!(1u64 << self.worker_id), Ordering::AcqRel);
            }
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if st.worker_idle[self.worker_id] {
                st.worker_idle[self.worker_id] = false;
                st.busy_workers += 1;
            }
            self.idle_marked = false;
        }
    }

    fn set_idle_and_check_deadlock(&mut self) -> bool {
        if self.worker_id < 64 {
            self.hub
                .idle_mask
                .fetch_or(1u64 << self.worker_id, Ordering::SeqCst);
        }
        let mut st = self
            .hub
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !self.idle_marked && !st.worker_idle[self.worker_id] {
            st.worker_idle[self.worker_id] = true;
            st.busy_workers = st.busy_workers.saturating_sub(1);
            self.idle_marked = true;
        }
        let all_idle = st.busy_workers == 0
            && st.total_timers == 0
            && st.total_in_flight_io == 0
            && st.pending_drain.is_none()
            && self.hub.pending_spawns.load(Ordering::SeqCst) == 0
            && self.hub.pending_events.load(Ordering::SeqCst) == 0;
        let notify_root = self.worker_id != 0 && all_idle;
        drop(st);
        if notify_root {
            self.hub.wakes[0].nudge();
        }
        self.worker_id == 0 && all_idle
    }

    fn schedule_timer(&mut self, deadline_us: u64, event: LocalTimerEvent) -> u64 {
        let timer_id = {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let id = st.next_timer_id;
            st.next_timer_id += 1;
            st.total_timers += 1;
            id
        };
        self.timers.insert((deadline_us, timer_id), event);
        self.timer_deadlines.insert(timer_id, deadline_us);
        timer_id
    }

    fn cancel_timer(&mut self, timer_id: u64) {
        if let Some(deadline) = self.timer_deadlines.remove(&timer_id)
            && self.timers.remove(&(deadline, timer_id)).is_some()
        {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.total_timers = st.total_timers.saturating_sub(1);
        }
    }

    fn drain_dropped_mailboxes(&mut self) {
        let dropped: Vec<u64> = self.dropped_mailboxes.borrow_mut().drain(..).collect();
        if dropped.is_empty() {
            return;
        }
        let mut wakes = Vec::new();
        {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for mbox_id in dropped {
                st.close_mailbox(&mut wakes, mbox_id);
            }
        }
        self.hub.deliver_wakes(wakes);
    }

    fn drain_inbox_events(&mut self) {
        let mut events = Vec::new();
        self.hub.wakes[self.worker_id].drain(&mut events);
        if events.is_empty() {
            return;
        }
        self.set_busy();
        let count = events.len();
        for ev in events {
            self.apply_worker_event(ev);
        }
        self.hub.pending_events.fetch_sub(count, Ordering::AcqRel);
    }

    fn apply_worker_event(&mut self, ev: WorkerEvent) {
        match ev {
            WorkerEvent::WakeReceive {
                pid,
                mailbox_id,
                want_signals,
                dest_reg,
                result_ty,
                next_pc,
                timer_id,
            } => {
                self.cancel_timer(timer_id);
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::CompletingReceive {
                        mailbox_id,
                        want_signals,
                        dest_reg,
                        result_ty,
                        next_pc,
                    };
                    self.ready.push_back(pid);
                }
            }
            WorkerEvent::ReceiveClosed {
                pid,
                dest_reg,
                result_ty,
                next_pc,
                timer_id,
            } => {
                self.cancel_timer(timer_id);
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::Runnable;
                }
                self.finish_unit_enum_err(pid, dest_reg, result_ty, next_pc, RECV_ERR_CLOSED, true);
            }
            WorkerEvent::SendWaitDone {
                pid,
                waiter_id,
                timer_id,
                dest_reg,
                result_ty,
                next_pc,
                ok,
            } => {
                self.cancel_timer(timer_id);
                let matches = self.procs.get(&pid).is_some_and(|p| {
                    matches!(
                        p.state,
                        LocalProcState::Waiting(LocalWait::SendWait { waiter_id: wid, .. })
                            if wid == waiter_id
                    )
                });
                if !matches {
                    return;
                }
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::Runnable;
                }
                if ok {
                    self.finish_ok_unit(pid, dest_reg, result_ty, next_pc);
                } else {
                    self.finish_unit_enum_err(
                        pid,
                        dest_reg,
                        result_ty,
                        next_pc,
                        SEND_ERR_DEAD,
                        true,
                    );
                }
            }
            WorkerEvent::StopWaitDone {
                pid,
                timer_id,
                dest_reg,
                result_ty,
                next_pc,
            } => {
                self.cancel_timer(timer_id);
                let matches = self.procs.get(&pid).is_some_and(|p| {
                    matches!(
                        p.state,
                        LocalProcState::Waiting(LocalWait::Stopping { timer_id: tid })
                            if tid == timer_id
                    )
                });
                if !matches {
                    return;
                }
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::Runnable;
                }
                self.finish_ok_unit(pid, dest_reg, result_ty, next_pc);
            }
            WorkerEvent::DropLocalProc { pid } => {
                if let Some(mut dead) = self.procs.remove(&pid) {
                    self.cancel_local_wait(&mut dead.state);
                    drop(dead);
                    self.drain_dropped_mailboxes();
                }
            }
            WorkerEvent::RootKilled { reason } => {
                if self.worker_id == 0 && self.root_outcome.is_none() {
                    let defect = self.build_proc_defect(0, reason, None, 0, None);
                    self.root_outcome = Some(ControlledOutcome::Stopped(defect));
                }
            }
            WorkerEvent::IoComplete(done) => {
                {
                    let mut st = self
                        .hub
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    st.total_in_flight_io = st.total_in_flight_io.saturating_sub(1);
                }
                self.apply_io_completion(done);
            }
            WorkerEvent::SyncCodeServer | WorkerEvent::ReclaimOld => {
                self.sync_code_server();
            }
        }
    }

    fn cancel_local_wait(&mut self, state: &mut LocalProcState) {
        let prev = std::mem::replace(state, LocalProcState::Runnable);
        let LocalProcState::Waiting(wait) = prev else {
            return;
        };
        match wait {
            LocalWait::Receive { timer_id }
            | LocalWait::SendWait { timer_id, .. }
            | LocalWait::Sleep { timer_id }
            | LocalWait::Stopping { timer_id }
            | LocalWait::HttpBackoff { timer_id } => {
                self.cancel_timer(timer_id);
            }
            LocalWait::HostIo { cancel, .. } | LocalWait::HttpAccept { cancel, .. } => {
                cancel.store(true, Ordering::Release);
            }
        }
    }

    fn fire_due_timers(&mut self) {
        let now = self.hub.now_us();
        loop {
            let next_key = self
                .timers
                .keys()
                .next()
                .copied()
                .filter(|&(deadline, _)| deadline <= now);
            let Some(key) = next_key else {
                break;
            };
            let (_, timer_id) = key;
            self.timer_deadlines.remove(&timer_id);
            let Some(ev) = self.timers.remove(&key) else {
                continue;
            };
            {
                let mut st = self
                    .hub
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                st.total_timers = st.total_timers.saturating_sub(1);
            }
            self.fire_timer_event(timer_id, ev);
        }
    }

    fn fire_timer_event(&mut self, timer_id: u64, ev: LocalTimerEvent) {
        match ev {
            LocalTimerEvent::ReceiveTimeout {
                pid,
                mailbox_id,
                dest_reg,
                result_ty,
                next_pc,
            } => {
                let claimed = {
                    let mut st = self
                        .hub
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let ok = st.procs.get(&pid).is_some_and(|p| {
                        matches!(
                            p.wait,
                            MetaWait::Receive { timer_id: id, .. } if id == timer_id
                        )
                    });
                    if ok {
                        if let Some(p) = st.procs.get_mut(&pid) {
                            p.wait = MetaWait::None;
                        }
                        if let Some(slot) = st.mailboxes.get_mut(&mailbox_id)
                            && slot
                                .recv_waiter
                                .as_ref()
                                .is_some_and(|w| w.timer_id == timer_id)
                        {
                            slot.recv_waiter = None;
                        }
                    }
                    ok
                };
                if claimed {
                    if let Some(proc) = self.procs.get_mut(&pid) {
                        proc.state = LocalProcState::Runnable;
                    }
                    self.finish_unit_enum_err(
                        pid,
                        dest_reg,
                        result_ty,
                        next_pc,
                        RECV_ERR_TIMED_OUT,
                        true,
                    );
                }
            }
            LocalTimerEvent::SendWaitTimeout {
                pid,
                mailbox_id,
                waiter_id,
                dest_reg,
                result_ty,
                next_pc,
            } => {
                let claimed = {
                    let mut st = self
                        .hub
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let ok = st.procs.get(&pid).is_some_and(|p| {
                        matches!(
                            p.wait,
                            MetaWait::SendWait {
                                waiter_id: wid,
                                timer_id: tid,
                                ..
                            } if wid == waiter_id && tid == timer_id
                        )
                    });
                    if ok {
                        if let Some(p) = st.procs.get_mut(&pid) {
                            p.wait = MetaWait::None;
                        }
                        if let Some(slot) = st.mailboxes.get_mut(&mailbox_id) {
                            slot.send_waiters.retain(|w| w.waiter_id != waiter_id);
                        }
                    }
                    ok
                };
                if claimed {
                    if let Some(proc) = self.procs.get_mut(&pid) {
                        proc.state = LocalProcState::Runnable;
                    }
                    self.finish_unit_enum_err(
                        pid,
                        dest_reg,
                        result_ty,
                        next_pc,
                        SEND_ERR_FULL,
                        true,
                    );
                }
            }
            LocalTimerEvent::SleepWake {
                pid,
                dest_reg,
                next_pc,
            } => {
                let still_waiting = self.procs.get(&pid).is_some_and(|p| {
                    matches!(
                        p.state,
                        LocalProcState::Waiting(LocalWait::Sleep { timer_id: id }) if id == timer_id
                    )
                });
                if !still_waiting {
                    return;
                }
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::Runnable;
                }
                self.finish_op_ok(pid, dest_reg, next_pc, Value::Unit);
            }
            LocalTimerEvent::StopEscalation { target_pid } => {
                self.terminate_in_hub(target_pid, ExitReason::Killed);
            }
            LocalTimerEvent::HttpCapacityBackoff {
                pid,
                dest_reg,
                result_ty,
                next_pc,
            } => {
                let still_waiting = self.procs.get(&pid).is_some_and(|p| {
                    matches!(
                        p.state,
                        LocalProcState::Waiting(LocalWait::HttpBackoff { timer_id: id }) if id == timer_id
                    )
                });
                if !still_waiting {
                    return;
                }
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::Runnable;
                }
                self.finish_http_err(
                    pid,
                    dest_reg,
                    result_ty,
                    next_pc,
                    &HttpServerErr::TooManyConnections,
                );
            }
        }
    }

    fn terminate_in_hub(&mut self, pid: u64, reason: ExitReason) {
        let mut wakes = Vec::new();
        {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.terminate_process(&mut wakes, pid, reason, self.hub.worker_count);
        }
        self.deliver_split_wakes(wakes);
    }

    fn claim_and_materialize(&mut self, job: SpawnJob) {
        if self.code_server.get(job.generation).is_none() {
            self.sync_code_server();
        }
        let claimed = {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(meta) = st.procs.get_mut(&job.pid) {
                meta.owner_worker = Some(self.worker_id);
                Some(std::mem::take(&mut meta.pending_events))
            } else {
                None
            }
        };
        let Some(pending_events) = claimed else {
            return;
        };
        let child_limits = Limits {
            stack_size: self.hub.root_limits.stack_size,
            call_depth: self.hub.root_limits.call_depth,
            heap_size: job.child_heap_limit,
        };
        let child_heap = Heap::new_with_hash_key(job.child_heap_limit, self.hub.root_hash_key);
        let init = match job.kind {
            SpawnKind::Process { mailbox_id, seed } => match seed {
                None => Err(ExitReason::OutOfMemory),
                Some(seed) => self.init_send_child_stack(
                    job.generation,
                    seed,
                    &child_heap,
                    child_limits,
                    job.pid,
                    mailbox_id,
                ),
            },
            SpawnKind::HttpExchange { accepted, seed } => match seed {
                None => Err(ExitReason::OutOfMemory),
                Some(seed) => self.init_send_http_child_stack(
                    job.generation,
                    seed,
                    &child_heap,
                    child_limits,
                    accepted,
                ),
            },
        };
        match init {
            Ok((stack, stack_bytes)) => {
                self.procs.insert(
                    job.pid,
                    LocalProc {
                        generation: job.generation,
                        heap: ProcHeap::Owned(child_heap),
                        limits: child_limits,
                        stack,
                        stack_bytes,
                        state: LocalProcState::Runnable,
                    },
                );
                self.ready.push_back(job.pid);
                for ev in pending_events {
                    self.apply_worker_event(ev);
                }
            }
            Err(reason) => {
                self.terminate_in_hub(job.pid, reason);
            }
        }
    }

    fn init_send_child_stack(
        &mut self,
        gen_id: u64,
        seed: SendWorkerClosureSeed,
        child_heap: &Heap,
        child_limits: Limits,
        child_pid: u64,
        mailbox_id: u64,
    ) -> Result<(VmStack, usize), ExitReason> {
        let seed_fn = seed.function;
        let file = self.code_server.file_for(gen_id);
        let fn_def = &file.functions[seed_fn as usize];
        let stack_bytes = frame_size_bytes(fn_def.register_types.len());
        if child_limits.call_depth < 1 || stack_bytes > child_limits.stack_size {
            return Err(ExitReason::stopped("out of stack"));
        }
        let mbox_val = child_heap
            .alloc_capability(
                Capability::Mailbox,
                fn_def.parameters[0].ty,
                Rc::new(MailboxHandle {
                    mailbox_id,
                    owner_pid: child_pid,
                    scheduler_id: self.hub.scheduler_id,
                    closed: Rc::new(Cell::new(false)),
                    on_drop: Rc::clone(&self.dropped_mailboxes),
                }),
            )
            .map_err(|_| ExitReason::OutOfMemory)?;
        let closure_val = seed
            .restore(child_heap, &file.types, self.host)
            .map_err(|err| match err {
                SpawnSeedError::OutOfMemory | SpawnSeedError::ChildOutOfMemory => {
                    ExitReason::OutOfMemory
                }
                _ => ExitReason::stopped("failed to restore worker closure"),
            })?;
        let mut stack = VmStack::with_initial_frame(file, seed_fn, vec![mbox_val], stack_bytes);
        let env_slot = fn_def.parameters.len();
        if env_slot < stack.regs.len() {
            stack.regs[env_slot] = closure_val;
            stack.states[env_slot] = RegState::Owned;
        }
        Ok((stack, stack_bytes))
    }

    fn init_local_child_stack(
        &mut self,
        gen_id: u64,
        seed: WorkerClosureSeed,
        child_heap: &Heap,
        child_limits: Limits,
        child_pid: u64,
        mailbox_id: u64,
    ) -> Result<(VmStack, usize), ExitReason> {
        let seed_fn = seed.function;
        let file = self.code_server.file_for(gen_id);
        let fn_def = &file.functions[seed_fn as usize];
        let stack_bytes = frame_size_bytes(fn_def.register_types.len());
        if child_limits.call_depth < 1 || stack_bytes > child_limits.stack_size {
            return Err(ExitReason::stopped("out of stack"));
        }
        let mbox_val = child_heap
            .alloc_capability(
                Capability::Mailbox,
                fn_def.parameters[0].ty,
                Rc::new(MailboxHandle {
                    mailbox_id,
                    owner_pid: child_pid,
                    scheduler_id: self.hub.scheduler_id,
                    closed: Rc::new(Cell::new(false)),
                    on_drop: Rc::clone(&self.dropped_mailboxes),
                }),
            )
            .map_err(|_| ExitReason::OutOfMemory)?;
        let closure_val = seed
            .restore(child_heap, &file.types, self.host)
            .map_err(|err| match err {
                SpawnSeedError::OutOfMemory | SpawnSeedError::ChildOutOfMemory => {
                    ExitReason::OutOfMemory
                }
                _ => ExitReason::stopped("failed to restore worker closure"),
            })?;
        let mut stack = VmStack::with_initial_frame(file, seed_fn, vec![mbox_val], stack_bytes);
        let env_slot = fn_def.parameters.len();
        if env_slot < stack.regs.len() {
            stack.regs[env_slot] = closure_val;
            stack.states[env_slot] = RegState::Owned;
        }
        Ok((stack, stack_bytes))
    }

    fn init_send_http_child_stack(
        &mut self,
        gen_id: u64,
        seed: SendWorkerClosureSeed,
        child_heap: &Heap,
        child_limits: Limits,
        accepted: AcceptedExchange,
    ) -> Result<(VmStack, usize), ExitReason> {
        let seed_fn = seed.function;
        let file = self.code_server.file_for(gen_id);
        let fn_def = &file.functions[seed_fn as usize];
        let stack_bytes = frame_size_bytes(fn_def.register_types.len());
        if child_limits.call_depth < 1 || stack_bytes > child_limits.stack_size {
            return Err(ExitReason::stopped("out of stack"));
        }
        let ex_val = alloc_accepted_exchange(child_heap, fn_def.parameters[0].ty, accepted)
            .map_err(|_| ExitReason::OutOfMemory)?;
        let closure_val = seed
            .restore(child_heap, &file.types, self.host)
            .map_err(|err| match err {
                SpawnSeedError::OutOfMemory | SpawnSeedError::ChildOutOfMemory => {
                    ExitReason::OutOfMemory
                }
                _ => ExitReason::stopped("failed to restore handler closure"),
            })?;
        let mut stack = VmStack::with_initial_frame(file, seed_fn, vec![ex_val], stack_bytes);
        let env_slot = fn_def.parameters.len();
        if env_slot < stack.regs.len() {
            stack.regs[env_slot] = closure_val;
            stack.states[env_slot] = RegState::Owned;
        }
        Ok((stack, stack_bytes))
    }

    fn init_local_http_child_stack(
        &mut self,
        gen_id: u64,
        seed: WorkerClosureSeed,
        child_heap: &Heap,
        child_limits: Limits,
        accepted: AcceptedExchange,
    ) -> Result<(VmStack, usize), ExitReason> {
        let seed_fn = seed.function;
        let file = self.code_server.file_for(gen_id);
        let fn_def = &file.functions[seed_fn as usize];
        let stack_bytes = frame_size_bytes(fn_def.register_types.len());
        if child_limits.call_depth < 1 || stack_bytes > child_limits.stack_size {
            return Err(ExitReason::stopped("out of stack"));
        }
        let ex_val = alloc_accepted_exchange(child_heap, fn_def.parameters[0].ty, accepted)
            .map_err(|_| ExitReason::OutOfMemory)?;
        let closure_val = seed
            .restore(child_heap, &file.types, self.host)
            .map_err(|err| match err {
                SpawnSeedError::OutOfMemory | SpawnSeedError::ChildOutOfMemory => {
                    ExitReason::OutOfMemory
                }
                _ => ExitReason::stopped("failed to restore handler closure"),
            })?;
        let mut stack = VmStack::with_initial_frame(file, seed_fn, vec![ex_val], stack_bytes);
        let env_slot = fn_def.parameters.len();
        if env_slot < stack.regs.len() {
            stack.regs[env_slot] = closure_val;
            stack.states[env_slot] = RegState::Owned;
        }
        Ok((stack, stack_bytes))
    }

    fn run_loop(&mut self) -> Option<ControlledOutcome> {
        loop {
            if self.worker_id == 0 {
                if let Some(outcome) = self.root_outcome.take() {
                    return Some(outcome);
                }
                if let Some(ref mut keep) = self.keep_running
                    && !keep()
                {
                    return Some(ControlledOutcome::Cancelled);
                }
            } else if self.hub.shutdown.load(Ordering::Acquire) {
                return None;
            }

            self.drain_dropped_mailboxes();
            self.drain_inbox_events();
            if self.worker_id == 0 {
                self.poll_upgrade_commands();
                self.check_pending_drain();
            }
            self.fire_due_timers();

            if self.worker_id == 0
                && let Some(outcome) = self.root_outcome.take()
            {
                return Some(outcome);
            }

            if let Some(pid) = self.ready.pop_front() {
                if !self.procs.contains_key(&pid) {
                    continue;
                }
                self.set_busy();
                self.run_process_slice(pid);
                self.drain_dropped_mailboxes();
                continue;
            }

            if let Some(job) = self.hub.steal_spawn_job(self.worker_id) {
                self.set_busy();
                self.claim_and_materialize(job);
                continue;
            }

            if self.worker_id == 0 {
                if !self.procs.contains_key(&0) {
                    return Some(
                        self.root_outcome
                            .take()
                            .unwrap_or(ControlledOutcome::Returned(Value::Unit)),
                    );
                }
                if let Some(ref mut keep) = self.keep_running
                    && !keep()
                {
                    return Some(ControlledOutcome::Cancelled);
                }
            } else if self.hub.shutdown.load(Ordering::Acquire) {
                return None;
            }

            if self.set_idle_and_check_deadlock() {
                return Some(ControlledOutcome::Stopped(self.build_proc_defect(
                    0,
                    "internal error: scheduler deadlock".to_string(),
                    None,
                    0,
                    None,
                )));
            }

            if self.hub.pending_spawns.load(Ordering::SeqCst) > 0 {
                self.set_busy();
                continue;
            }
            if self.worker_id != 0 && self.hub.shutdown.load(Ordering::SeqCst) {
                return None;
            }

            let now = self.hub.now_us();
            let next_timer_wait = self
                .timers
                .keys()
                .next()
                .map(|&(deadline, _)| Duration::from_micros(deadline.saturating_sub(now)));
            let drain_wait = if self.worker_id == 0 {
                let st = self
                    .hub
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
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
            self.hub.wakes[self.worker_id].wait(wait_dur);
            self.set_busy();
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
                    let check_now = {
                        let mut st = self
                            .hub
                            .state
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        if st.old_gen.is_none() {
                            let _ = reply.send(Ok(DrainOutcome::Drained));
                            false
                        } else if st.pending_drain.is_some() {
                            let pinned = st.pinned_old_pids();
                            let _ = reply.send(Err(pinned));
                            false
                        } else {
                            st.pending_drain = Some(PendingDrain {
                                deadline: Instant::now() + Duration::from_millis(timeout_ms),
                                force_purge,
                                reply,
                            });
                            true
                        }
                    };
                    if check_now {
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
                    let has_old = {
                        let st = self
                            .hub
                            .state
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        st.old_gen.is_some()
                    };
                    if has_old {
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
                    let image = match Image::init(file, self.hub.root_limits) {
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
                    let shared = SharedCodeGen::from_generation(&new_gen);
                    self.code_server.promote(new_gen);

                    let mut wakes = Vec::new();
                    {
                        let mut st = self
                            .hub
                            .state
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        let prev = std::mem::replace(&mut st.current_gen, shared);
                        st.old_gen = Some(prev);
                        st.old_process_count = st.procs.len();
                        let mut mboxes_to_signal = Vec::new();
                        for meta in st.procs.values_mut() {
                            meta.code_swap_pending = true;
                            mboxes_to_signal.extend_from_slice(&meta.owned_mailboxes);
                        }
                        let mut overflow_queue = VecDeque::new();
                        for mbox_id in mboxes_to_signal {
                            if let Err(victim) =
                                st.try_enqueue_signal(&mut wakes, mbox_id, SignalKind::CodeSwap)
                            {
                                st.enqueue_overflow_victim(&mut wakes, &mut overflow_queue, victim);
                            }
                        }
                        while let Some((vpid, vreason)) = overflow_queue.pop_front() {
                            st.terminate_process(&mut wakes, vpid, vreason, self.hub.worker_count);
                        }
                        for wid in 1..self.hub.worker_count {
                            wakes.push((wid, WorkerEvent::SyncCodeServer));
                        }
                        if st.old_process_count == 0 {
                            st.old_gen = None;
                            for wid in 0..self.hub.worker_count {
                                wakes.push((wid, WorkerEvent::ReclaimOld));
                            }
                        }
                    }
                    self.deliver_split_wakes(wakes);
                    let _ = reply.send(Ok(new_gen_id));
                }
            }
        }
    }

    fn check_pending_drain(&mut self) {
        let mut wakes = Vec::new();
        let mut need_reenter_root = false;
        let mut purge_reply = None;
        {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(ref drain) = st.pending_drain else {
                return;
            };
            if st.old_process_count == 0 || st.old_gen.is_none() {
                st.old_gen = None;
                for wid in 0..self.hub.worker_count {
                    wakes.push((wid, WorkerEvent::ReclaimOld));
                }
                if let Some(drain) = st.pending_drain.take() {
                    let _ = drain.reply.send(Ok(DrainOutcome::Drained));
                }
            } else if Instant::now() >= drain.deadline {
                let Some(drain) = st.pending_drain.take() else {
                    return;
                };
                let pinned = st.pinned_old_pids();
                if !drain.force_purge {
                    let _ = drain.reply.send(Err(pinned));
                } else {
                    let count = pinned.len();
                    for pid in pinned {
                        if pid != 0 && st.procs.contains_key(&pid) {
                            st.terminate_process(
                                &mut wakes,
                                pid,
                                ExitReason::CodePurged,
                                self.hub.worker_count,
                            );
                        }
                    }
                    let cur_id = st.current_gen.id;
                    if st.procs.get(&0).is_some_and(|p| p.generation != cur_id) {
                        need_reenter_root = true;
                    }
                    purge_reply = Some((drain.reply, count));
                }
            }
        }
        self.deliver_split_wakes(wakes);
        if need_reenter_root {
            let _ = self.reenter_main_in_current();
        }
        if let Some((reply, count)) = purge_reply {
            let _ = reply.send(Ok(DrainOutcome::Purged { count }));
        }
    }

    fn reenter_main_in_current(&mut self) -> Result<(), String> {
        self.sync_code_server();
        let cur_id = self.code_server.current_id();
        let mut wakes = Vec::new();
        if let Some(mut dead_local) = self.procs.remove(&0) {
            self.cancel_local_wait(&mut dead_local.state);
            drop(dead_local);
            self.drain_dropped_mailboxes();
        }
        {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(meta) = st.procs.get_mut(&0) {
                let old_gen = meta.generation;
                let prev_wait = std::mem::replace(&mut meta.wait, MetaWait::None);
                let owned_mboxes = std::mem::take(&mut meta.owned_mailboxes);
                let outgoing_mons = std::mem::take(&mut meta.outgoing_monitors);
                meta.trap_exits_mailboxes.clear();
                meta.generation = cur_id;
                meta.code_swap_pending = false;
                st.cancel_meta_wait(0, prev_wait);
                for mbox_id in owned_mboxes {
                    st.close_mailbox(&mut wakes, mbox_id);
                }
                for mon_id in outgoing_mons {
                    if let Some(entry) = st.monitors.remove(&mon_id) {
                        if let Some(target) = st.procs.get_mut(&entry.target_pid) {
                            target.incoming_monitors.remove(&mon_id);
                        }
                        if let Some(slot) = st.mailboxes.get_mut(&entry.dest_mailbox_id) {
                            slot.attached_monitors.remove(&mon_id);
                        }
                    }
                }
                if old_gen != cur_id {
                    st.release_old_process_slot(&mut wakes, self.hub.worker_count);
                }
            }
        }
        self.deliver_split_wakes(wakes);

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
        let new_heap = Heap::new_with_hash_key(self.hub.root_limits.heap_size, self.hub.root_hash_key);
        let built = crate::build_main_entry_stack(
            cur.image(),
            main_fn,
            &cur.actors_by_name,
            &cur.external_actors,
            &new_heap,
            self.host,
            self.hub.root_limits,
        );
        match built {
            Ok((stack, stack_bytes)) => {
                let init_vals = stack.regs.clone();
                self.procs.insert(
                    0,
                    LocalProc {
                        generation: cur_id,
                        heap: ProcHeap::Owned(new_heap),
                        limits: self.hub.root_limits,
                        stack,
                        stack_bytes,
                        state: LocalProcState::Runnable,
                    },
                );
                for val in &init_vals {
                    if let Value::Ref(r) = val
                        && let HeapObj::Capability(cap) = r.obj()
                    {
                        match cap.kind {
                            Capability::Clock => self.host.register_fake_clock(val),
                            Capability::Processes => {
                                let _ = self.bind_processes_cap(val);
                            }
                            _ => {}
                        }
                    }
                }
                self.ready.push_back(0);
                Ok(())
            }
            Err(defect) => {
                let msg = defect.reason.clone();
                self.root_outcome = Some(ControlledOutcome::Stopped(*defect));
                Err(msg)
            }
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

        let Some(mut proc) = self.procs.remove(&pid) else {
            return;
        };
        let (step_outcome, executed) = {
            let img = self.code_server.image_for(proc.generation);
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
                work_remaining: None,
                reductions_left: Some(MO_LIMIT_PROCESS_REDUCTIONS),
                can_suspend: true,
                offload_blocking_io: true,
                keep_running: if self.worker_id == 0 {
                    self.keep_running.as_deref_mut()
                } else {
                    None
                },
                trace: None,
                observer: None,
                pause_at_step: None,
                steps_done: 0,
                captured: None,
                inspect_target: None,
                inspected: None,
            };
            let outcome = ctx.run_step();
            (outcome, ctx.steps_done)
        };
        if executed > 0 {
            self.hub.total_steps.fetch_add(executed, Ordering::Relaxed);
        }
        self.procs.insert(pid, proc);
        self.drain_dropped_mailboxes();

        match step_outcome {
            StepOutcome::Yielded => {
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
            self.root_outcome = Some(outcome);
            return;
        }
        if self.worker_id == 0
            && matches!(outcome, ControlledOutcome::Cancelled)
            && self.keep_running.as_mut().is_some_and(|keep| !keep())
        {
            self.root_outcome = Some(ControlledOutcome::Cancelled);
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
        self.terminate_in_hub(pid, reason);
    }

    fn handle_blocking_io(&mut self, pid: u64, mut suspend: BlockingIoSuspend) {
        let Some(work) = suspend.pending.take_work() else {
            self.ready.push_back(pid);
            return;
        };
        let io_id = {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let id = st.next_io_id;
            st.next_io_id += 1;
            id
        };
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.state = LocalProcState::Waiting(LocalWait::HostIo {
                io_id,
                pending: Box::new(suspend.pending),
                cancel: suspend.cancel,
                dest_reg: suspend.dest_reg,
                next_pc: suspend.next_pc,
            });
        }
        self.hub.submit_io(self.worker_id, pid, io_id, work);
    }

    fn apply_io_completion(&mut self, completion: IoCompletion) {
        let Some(proc) = self.procs.get_mut(&completion.pid) else {
            return;
        };
        let is_http_accept = matches!(
            &proc.state,
            LocalProcState::Waiting(LocalWait::HttpAccept { io_id, .. })
                if *io_id == completion.io_id
        );
        if is_http_accept {
            let LocalProcState::Waiting(LocalWait::HttpAccept {
                budget,
                seed,
                child_heap_limit,
                dest_reg,
                result_ty,
                next_pc,
                ..
            }) = std::mem::replace(&mut proc.state, LocalProcState::Runnable)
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
                completion.done,
            );
            return;
        }
        let matches_io = matches!(
            &proc.state,
            LocalProcState::Waiting(LocalWait::HostIo { io_id, .. }) if *io_id == completion.io_id
        );
        if !matches_io {
            return;
        }
        let LocalProcState::Waiting(LocalWait::HostIo {
            pending,
            dest_reg,
            next_pc,
            ..
        }) = std::mem::replace(&mut proc.state, LocalProcState::Runnable)
        else {
            return;
        };
        let proc_gen = proc.generation;
        let file = self
            .code_server
            .get(proc_gen)
            .unwrap_or_else(|| self.code_server.current())
            .file();
        let res = finish_blocking_io(
            proc.heap.as_heap(),
            &file.types,
            *pending,
            completion.done,
        );
        match res {
            Ok(val) => {
                complete_host_op_local(file, proc, dest_reg, next_pc, val);
                self.ready.push_back(completion.pid);
            }
            Err(err) => self.handle_host_error(completion.pid, err),
        }
    }

    fn handle_clock_sleep(&mut self, pid: u64, req: ClockSleepRequest) {
        let is_fake = match clock_sleep_validate(&req.clock_val, req.duration_us) {
            Ok(kind) => kind == mo_host::ClockSleepKind::Fake,
            Err(err) => {
                self.handle_host_error(pid, err);
                return;
            }
        };
        if req.duration_us == 0 {
            self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
            return;
        }
        if is_fake {
            if let Err(err) = clock_advance_fake(&req.clock_val, req.duration_us) {
                self.handle_host_error(pid, err);
                return;
            }
            self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
            return;
        }
        let deadline = self.hub.now_us().saturating_add(req.duration_us as u64);
        let timer_id = self.schedule_timer(
            deadline,
            LocalTimerEvent::SleepWake {
                pid,
                dest_reg: req.dest_reg,
                next_pc: req.next_pc,
            },
        );
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.state = LocalProcState::Waiting(LocalWait::Sleep { timer_id });
        }
    }

    fn bind_processes_cap(&self, val: &Value) -> Option<Arc<ProcessesCap>> {
        let cap = val.as_capability();
        let inner = cap
            .inner
            .downcast_ref::<Arc<ProcessesCap>>()
            .map(Arc::clone)?;
        let bound = inner.scheduler_id.load(Ordering::Acquire);
        if bound == 0 {
            if inner
                .scheduler_id
                .compare_exchange(
                    0,
                    self.hub.scheduler_id,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
                && inner.scheduler_id.load(Ordering::Acquire) != self.hub.scheduler_id
            {
                return None;
            }
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.track_bound_cap(&inner);
            Some(inner)
        } else if bound == self.hub.scheduler_id {
            Some(inner)
        } else {
            None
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
            HostOpId::ProcessSwap => self.op_process_swap(pid, req),
            HostOpId::ProcessCodeUpgraded => self.op_code_upgraded(pid, req),
            HostOpId::HttpListenerAcceptSpawn => self.op_http_accept_spawn(pid, req),
            _ => self.fail_bug(pid, "unsupported scheduler operation in multi-core mode"),
        }
    }

    fn op_code_upgraded(&mut self, pid: u64, req: ProcessOpRequest) {
        let upgraded = if self.bind_processes_cap(&req.args[0]).is_some() {
            let st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.procs
                .get(&pid)
                .is_some_and(|m| m.code_swap_pending || m.generation != st.current_gen.id)
        } else {
            false
        };
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Bool(upgraded));
    }

    fn op_process_swap(&mut self, pid: u64, req: ProcessOpRequest) {
        self.sync_code_server();
        let Some(mbox) = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
        else {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SWAP_ERR_NOT_OWNER,
                true,
            );
            return;
        };
        let primary_mailbox_id = mbox.mailbox_id;
        if mbox.scheduler_id != self.hub.scheduler_id || mbox.owner_pid != pid {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SWAP_ERR_NOT_OWNER,
                true,
            );
            return;
        }
        let Some((old_gen, proc_limits)) = self.procs.get(&pid).map(|p| (p.generation, p.limits))
        else {
            return;
        };
        let cur_gen = self.code_server.current_id();
        let Some(old_slot) = self.code_server.get(old_gen) else {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SWAP_ERR_ENTRY_NOT_FOUND,
                true,
            );
            return;
        };
        let Some(entry_name) = resolve_swap_entry_name(old_slot.file(), &req.args[1]) else {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SWAP_ERR_ENTRY_NOT_FOUND,
                true,
            );
            return;
        };
        let cur_slot = self.code_server.current();
        let Some(&new_fn_idx) = cur_slot.fn_by_name.get(&entry_name) else {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SWAP_ERR_ENTRY_NOT_FOUND,
                true,
            );
            return;
        };
        let cur_file = cur_slot.file();
        let cur_fn = &cur_file.functions[new_fn_idx as usize];
        if cur_fn.parameters.len() != 2
            || cur_file.types.get(cur_fn.parameters[0].ty).capability != Some(Capability::Mailbox)
            || cur_file.types.get(cur_fn.result_type).kind != mo_bytecode::TypeKind::Unit
        {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SWAP_ERR_SCHEMA_MISMATCH,
                true,
            );
            return;
        }

        let old_file = old_slot.file();
        let old_mbox_ty = req.arg_types[0];
        let old_msg_ty = old_file.types.get(old_mbox_ty).parameters[0];
        let cur_mbox_ty = cur_fn.parameters[0].ty;
        let cur_msg_ty = cur_file.types.get(cur_mbox_ty).parameters[0];
        let old_state_ty = req.arg_types[2];
        let cur_state_ty = cur_fn.parameters[1].ty;

        let primary_schema = match verify_message_schema_equal(
            &old_file.types,
            old_msg_ty,
            &cur_file.types,
            cur_msg_ty,
        ) {
            Ok(s) => s,
            Err(_) => {
                self.finish_unit_enum_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    SWAP_ERR_SCHEMA_MISMATCH,
                    true,
                );
                return;
            }
        };

        let stack_bytes = frame_size_bytes(cur_fn.register_types.len());
        if proc_limits.call_depth < 1 || stack_bytes > proc_limits.stack_size {
            self.fail_bug(pid, "out of stack");
            return;
        }

        let new_heap = Heap::new_with_hash_key(proc_limits.heap_size, self.hub.root_hash_key);
        let new_inbox = match new_heap.alloc_capability(
            Capability::Mailbox,
            cur_mbox_ty,
            Rc::clone(&req.args[0].as_capability().inner),
        ) {
            Ok(v) => v,
            Err(_) => {
                self.handle_oom(pid);
                return;
            }
        };

        let rehydrate_res = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let mut swap_ctx = SwapStateCtx::new(
                old_file,
                cur_file,
                &old_slot.actors_by_name,
                &cur_slot.actors_by_name,
                &cur_slot.external_actors,
                old_gen == cur_gen,
                self.hub.scheduler_id,
                pid,
                proc.heap.as_heap(),
                &new_heap,
            );
            swap_ctx.retained_mailboxes.push(RetainedMailbox {
                mailbox_id: primary_mailbox_id,
                old_msg_ty,
                cur_msg_ty,
            });
            swap_ctx
                .rehydrate(old_state_ty, cur_state_ty, &req.args[2])
                .map(|val| (val, swap_ctx.retained_mailboxes))
        };
        let (new_state, retained_mailboxes) = match rehydrate_res {
            Ok(pair) => pair,
            Err(SwapStateError::NotOwner) => {
                self.finish_unit_enum_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    SWAP_ERR_NOT_OWNER,
                    true,
                );
                return;
            }
            Err(SwapStateError::SchemaMismatch) => {
                self.finish_unit_enum_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    SWAP_ERR_SCHEMA_MISMATCH,
                    true,
                );
                return;
            }
            Err(SwapStateError::UntransferableState) => {
                self.finish_unit_enum_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    SWAP_ERR_UNTRANSFERABLE_STATE,
                    true,
                );
                return;
            }
            Err(SwapStateError::OutOfMemory) => {
                self.handle_oom(pid);
                return;
            }
        };

        let mut retained_schemas: Vec<(RetainedMailbox, Vec<u8>)> =
            Vec::with_capacity(retained_mailboxes.len());
        for rm in retained_mailboxes {
            if rm.mailbox_id == primary_mailbox_id {
                retained_schemas.push((rm, primary_schema.clone()));
            } else {
                match verify_message_schema_equal(
                    &old_file.types,
                    rm.old_msg_ty,
                    &cur_file.types,
                    rm.cur_msg_ty,
                ) {
                    Ok(s) => retained_schemas.push((rm, s)),
                    Err(_) => {
                        self.finish_unit_enum_err(
                            pid,
                            req.dest_reg,
                            req.result_ty,
                            req.next_pc,
                            SWAP_ERR_SCHEMA_MISMATCH,
                            true,
                        );
                        return;
                    }
                }
            }
        }

        let new_stack =
            VmStack::with_initial_frame(cur_file, new_fn_idx, vec![new_inbox, new_state], stack_bytes);

        let mut wakes = Vec::new();
        let commit_err = {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !st.procs.contains_key(&pid) {
                return;
            }
            let mut validation_err = None;
            for (rm, schema) in &retained_schemas {
                let Some(slot) = st.mailboxes.get(&rm.mailbox_id) else {
                    validation_err = Some(SWAP_ERR_NOT_OWNER);
                    break;
                };
                if slot.owner_pid != pid {
                    validation_err = Some(SWAP_ERR_NOT_OWNER);
                    break;
                }
                if validate_mailbox_transcode(
                    &slot.queue,
                    &slot.send_waiters,
                    slot.generation,
                    cur_gen,
                    rm.old_msg_ty,
                    schema,
                )
                .is_err()
                {
                    validation_err = Some(SWAP_ERR_SCHEMA_MISMATCH);
                    break;
                }
            }
            if let Some(err_tag) = validation_err {
                Some(err_tag)
            } else {
                for (rm, _) in &retained_schemas {
                    if let Some(slot) = st.mailboxes.get_mut(&rm.mailbox_id) {
                        commit_mailbox_transcode(
                            &mut slot.queue,
                            &mut slot.send_waiters,
                            slot.generation,
                            cur_gen,
                            rm.cur_msg_ty,
                        );
                        slot.generation = cur_gen;
                        slot.msg_ty = rm.cur_msg_ty;
                    }
                }
                if let Some(meta) = st.procs.get_mut(&pid) {
                    meta.generation = cur_gen;
                    meta.code_swap_pending = false;
                }
                if old_gen != cur_gen {
                    st.release_old_process_slot(&mut wakes, self.hub.worker_count);
                }
                None
            }
        };
        if let Some(err_tag) = commit_err {
            self.finish_unit_enum_err(pid, req.dest_reg, req.result_ty, req.next_pc, err_tag, true);
            return;
        }
        self.deliver_split_wakes(wakes);

        let old_stack_and_heap = if let Some(proc) = self.procs.get_mut(&pid) {
            proc.generation = cur_gen;
            proc.state = LocalProcState::Runnable;
            proc.stack_bytes = stack_bytes;
            let prev_stack = std::mem::replace(&mut proc.stack, new_stack);
            let prev_heap = std::mem::replace(&mut proc.heap, ProcHeap::Owned(new_heap));
            Some((prev_stack, prev_heap))
        } else {
            None
        };
        drop(old_stack_and_heap);
        self.drain_dropped_mailboxes();
        self.ready.push_back(pid);
    }

    fn op_simulated(&mut self, pid: u64, req: ProcessOpRequest) {
        let seed = req.args[0].as_int() as u64;
        let inner = Arc::new(ProcessesCap {
            scheduler_id: AtomicU64::new(self.hub.scheduler_id),
            simulated_seed: Some(seed),
            budget: ChildBudget::root(),
        });
        {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.track_bound_cap(&inner);
        }
        let Some(proc) = self.procs.get(&pid) else {
            return;
        };
        let cap = proc.heap.as_heap().alloc_capability(
            Capability::Processes,
            req.result_ty,
            Rc::new(inner),
        );
        self.finish_op_result(pid, req.dest_reg, req.next_pc, cap);
    }

    fn op_self_id(&mut self, pid: u64, req: ProcessOpRequest) {
        let _ = self.bind_processes_cap(&req.args[0]);
        let Some(proc) = self.procs.get(&pid) else {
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
            let st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.procs.contains_key(&target)
        } else {
            false
        };
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Bool(alive));
    }

    fn op_max_children(&mut self, pid: u64, req: ProcessOpRequest) {
        let Some(cap) = self.bind_processes_cap(&req.args[0]) else {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_SHUTDOWN,
                true,
            );
            return;
        };
        let limit = req.args[1].as_int();
        if limit < 0 || limit > i64::from(cap.budget.limit) {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_INVALID_OPTIONS,
                true,
            );
            return;
        }
        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let types = &self.file_for_gen(proc_gen).types;
        let ok_ty = types.get(req.result_ty).cases[0].fields[0].ty;
        let narrowed = Arc::new(ProcessesCap {
            scheduler_id: AtomicU64::new(self.hub.scheduler_id),
            simulated_seed: cap.simulated_seed,
            budget: cap.budget.narrow(limit as u32),
        });
        {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.track_bound_cap(&narrowed);
        }
        let val = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let heap = proc.heap.as_heap();
            heap.alloc_capability(Capability::Processes, ok_ty, Rc::new(narrowed))
                .and_then(|v| heap.make_result(types, req.result_ty, Ok(v)))
        };
        self.finish_op_result(pid, req.dest_reg, req.next_pc, val);
    }

    fn op_open_mailbox(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_none() {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_SHUTDOWN,
                true,
            );
            return;
        }
        let capacity = req.args[1].as_int();
        if capacity < 1 || capacity > MO_LIMIT_PROCESS_MAX_MAILBOX as i64 {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_INVALID_OPTIONS,
                true,
            );
            return;
        }
        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let types = &self.file_for_gen(proc_gen).types;
        let tuple_ty = types.get(req.result_ty).cases[0].fields[0].ty;
        let tuple_def = types.get(tuple_ty);
        let pid_ty = tuple_def.parameters[0];
        let mbox_ty = tuple_def.parameters[1];
        let msg_ty = types.get(mbox_ty).parameters[0];
        let Some(tuple_layout) = types.find_tuple_layout(tuple_ty) else {
            self.fail_bug(pid, "missing tuple layout for open_mailbox");
            return;
        };

        let mailbox_id = {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !st.procs.contains_key(&pid) {
                return;
            }
            if st.mailboxes.len() >= MO_LIMIT_PROCESS_MAX_MAILBOXES as usize {
                None
            } else {
                let id = st.next_mailbox_id;
                st.next_mailbox_id += 1;
                st.mailboxes.insert(
                    id,
                    SharedMailbox {
                        owner_pid: pid,
                        generation: proc_gen,
                        msg_ty,
                        capacity: capacity as usize,
                        queue: VecDeque::new(),
                        data_count: 0,
                        signal_count: 0,
                        send_waiters: VecDeque::new(),
                        recv_waiter: None,
                        attached_monitors: BTreeSet::new(),
                    },
                );
                if let Some(meta) = st.procs.get_mut(&pid) {
                    meta.owned_mailboxes.push(id);
                }
                Some(id)
            }
        };
        let Some(mailbox_id) = mailbox_id else {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_TOO_MANY_MAILBOXES,
                true,
            );
            return;
        };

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
                    scheduler_id: self.hub.scheduler_id,
                }),
            );
            pid_cap.and_then(|p| {
                let m = heap.alloc_capability(
                    Capability::Mailbox,
                    mbox_ty,
                    Rc::new(MailboxHandle {
                        mailbox_id,
                        owner_pid: pid,
                        scheduler_id: self.hub.scheduler_id,
                        closed: Rc::clone(&closed),
                        on_drop: Rc::clone(&self.dropped_mailboxes),
                    }),
                )?;
                let tup = heap.construct(types, tuple_layout, vec![p, m])?;
                heap.make_result(types, req.result_ty, Ok(tup))
            })
        };
        match pid_val {
            Ok(val) => self.finish_op_ok(pid, req.dest_reg, req.next_pc, val),
            Err(_) => {
                closed.set(true);
                let mut wakes = Vec::new();
                {
                    let mut st = self
                        .hub
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    st.close_mailbox(&mut wakes, mailbox_id);
                }
                self.hub.deliver_wakes(wakes);
                self.handle_oom(pid);
            }
        }
    }

    fn op_spawn(&mut self, pid: u64, req: ProcessOpRequest, linked: bool) {
        let Some(cap) = self.bind_processes_cap(&req.args[0]) else {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_SHUTDOWN,
                true,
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
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_INVALID_OPTIONS,
                true,
            );
            return;
        }
        let child_heap_limit = usize::try_from(max_heap_bytes)
            .unwrap_or(self.hub.root_limits.heap_size)
            .min(self.hub.root_limits.heap_size);

        let precheck_err = {
            let st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(parent_meta) = st.procs.get(&pid) else {
                return;
            };
            if st.live_children >= MO_LIMIT_PROCESS_MAX_CHILDREN as usize
                || (linked && parent_meta.links.len() >= MO_LIMIT_PROCESS_MAX_LINKS as usize)
                || !cap.budget.can_reserve()
            {
                Some(SPAWN_ERR_TOO_MANY_CHILDREN)
            } else if st.mailboxes.len() >= MO_LIMIT_PROCESS_MAX_MAILBOXES as usize {
                Some(SPAWN_ERR_TOO_MANY_MAILBOXES)
            } else {
                None
            }
        };
        if let Some(err_tag) = precheck_err {
            self.finish_unit_enum_err(pid, req.dest_reg, req.result_ty, req.next_pc, err_tag, true);
            return;
        }

        let Some(parent_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let parent_file = self.code_server.file_for(parent_gen);
        let ok_pid_ty = parent_file.types.get(req.result_ty).cases[0].fields[0].ty;
        let child_msg_ty = parent_file.types.get(ok_pid_ty).parameters[0];
        let seed_res = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            WorkerClosureSeed::snapshot(
                proc.heap.as_heap(),
                parent_file,
                self.host,
                &req.args[2],
                child_heap_limit,
            )
        };
        let seed_opt = match seed_res {
            Ok(s) => Some(s),
            Err(SpawnSeedError::ChildOutOfMemory) => None,
            Err(SpawnSeedError::OutOfMemory) => {
                self.handle_oom(pid);
                return;
            }
            Err(_) => {
                self.finish_unit_enum_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    SPAWN_ERR_INVALID_OPTIONS,
                    true,
                );
                return;
            }
        };

        let remote_seed = match seed_opt {
            None => Ok(None),
            Some(seed) => match seed.try_into_send() {
                Ok(s) => Ok(Some(s)),
                Err(local) => Err(local),
            },
        };
        let can_queue_remote = remote_seed.is_ok() && self.hub.try_reserve_spawn_slot();

        let reserved_ids = {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !st.procs.contains_key(&pid) {
                drop(st);
                if can_queue_remote {
                    self.hub.release_spawn_slot();
                }
                return;
            }
            if st.live_children >= MO_LIMIT_PROCESS_MAX_CHILDREN as usize
                || (linked
                    && st
                        .procs
                        .get(&pid)
                        .is_some_and(|p| p.links.len() >= MO_LIMIT_PROCESS_MAX_LINKS as usize))
            {
                Err(SPAWN_ERR_TOO_MANY_CHILDREN)
            } else if st.mailboxes.len() >= MO_LIMIT_PROCESS_MAX_MAILBOXES as usize {
                Err(SPAWN_ERR_TOO_MANY_MAILBOXES)
            } else if !cap.budget.try_reserve() {
                Err(SPAWN_ERR_TOO_MANY_CHILDREN)
            } else {
                let child_pid = st.next_pid;
                st.next_pid += 1;
                let mailbox_id = st.next_mailbox_id;
                st.next_mailbox_id += 1;
                st.live_children += 1;
                if parent_gen != st.current_gen.id {
                    st.old_process_count += 1;
                }
                st.mailboxes.insert(
                    mailbox_id,
                    SharedMailbox {
                        owner_pid: child_pid,
                        generation: parent_gen,
                        msg_ty: child_msg_ty,
                        capacity: capacity as usize,
                        queue: VecDeque::new(),
                        data_count: 0,
                        signal_count: 0,
                        send_waiters: VecDeque::new(),
                        recv_waiter: None,
                        attached_monitors: BTreeSet::new(),
                    },
                );
                let mut links = BTreeSet::new();
                if linked {
                    links.insert(pid);
                    if let Some(parent) = st.procs.get_mut(&pid) {
                        parent.links.insert(child_pid);
                    }
                }
                let child_swap_pending = parent_gen != st.current_gen.id;
                st.procs.insert(
                    child_pid,
                    ProcMeta {
                        generation: parent_gen,
                        code_swap_pending: child_swap_pending,
                        owner_worker: if can_queue_remote {
                            None
                        } else {
                            Some(self.worker_id)
                        },
                        owned_mailboxes: vec![mailbox_id],
                        trap_exits_mailboxes: Vec::new(),
                        links,
                        outgoing_monitors: BTreeSet::new(),
                        incoming_monitors: BTreeSet::new(),
                        stop_waiters: Vec::new(),
                        budget: Some(Arc::clone(&cap.budget)),
                        wait: MetaWait::None,
                        pending_events: VecDeque::new(),
                    },
                );
                Ok((child_pid, mailbox_id))
            }
        };

        let (child_pid, mailbox_id) = match reserved_ids {
            Ok(ids) => ids,
            Err(err_tag) => {
                if can_queue_remote {
                    self.hub.release_spawn_slot();
                }
                self.finish_unit_enum_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    err_tag,
                    true,
                );
                return;
            }
        };

        let types = &self.file_for_gen(parent_gen).types;
        let parent_result = {
            let Some(proc) = self.procs.get(&pid) else {
                if can_queue_remote {
                    self.hub.release_spawn_slot();
                }
                self.rollback_unstarted_child(pid, child_pid, mailbox_id, &cap.budget);
                return;
            };
            let heap = proc.heap.as_heap();
            heap.alloc_capability(
                Capability::Pid,
                ok_pid_ty,
                Rc::new(ProcessPid {
                    mailbox_id,
                    owner_pid: child_pid,
                    scheduler_id: self.hub.scheduler_id,
                }),
            )
            .and_then(|v| heap.make_result(types, req.result_ty, Ok(v)))
        };
        let parent_val = match parent_result {
            Ok(v) => v,
            Err(_) => {
                if can_queue_remote {
                    self.hub.release_spawn_slot();
                }
                self.rollback_unstarted_child(pid, child_pid, mailbox_id, &cap.budget);
                self.handle_oom(pid);
                return;
            }
        };

        self.finish_op_ok(pid, req.dest_reg, req.next_pc, parent_val);

        if can_queue_remote {
            let send_seed = match remote_seed {
                Ok(s) => s,
                Err(_) => unreachable!("can_queue_remote implies remote_seed is Ok"),
            };
            self.hub.push_spawn_job_reserved(SpawnJob {
                pid: child_pid,
                generation: parent_gen,
                child_heap_limit,
                kind: SpawnKind::Process {
                    mailbox_id,
                    seed: send_seed,
                },
            });
            return;
        }

        let child_limits = Limits {
            stack_size: self.hub.root_limits.stack_size,
            call_depth: self.hub.root_limits.call_depth,
            heap_size: child_heap_limit,
        };
        let child_heap = Heap::new_with_hash_key(child_heap_limit, self.hub.root_hash_key);
        let child_init = match remote_seed {
            Ok(None) => Err(ExitReason::OutOfMemory),
            Ok(Some(seed)) => self.init_send_child_stack(
                parent_gen,
                seed,
                &child_heap,
                child_limits,
                child_pid,
                mailbox_id,
            ),
            Err(local_seed) => self.init_local_child_stack(
                parent_gen,
                local_seed,
                &child_heap,
                child_limits,
                child_pid,
                mailbox_id,
            ),
        };
        match child_init {
            Ok((stack, stack_bytes)) => {
                self.procs.insert(
                    child_pid,
                    LocalProc {
                        generation: parent_gen,
                        heap: ProcHeap::Owned(child_heap),
                        limits: child_limits,
                        stack,
                        stack_bytes,
                        state: LocalProcState::Runnable,
                    },
                );
                self.ready.push_back(child_pid);
            }
            Err(reason) => {
                self.terminate_in_hub(child_pid, reason);
            }
        }
    }

    fn op_monitor(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_none() {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_ALIVE,
                true,
            );
            return;
        }
        let Some(mbox) = req.args[1]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
        else {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
                true,
            );
            return;
        };
        let mailbox_id = mbox.mailbox_id;
        if mbox.scheduler_id != self.hub.scheduler_id || mbox.owner_pid != pid {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
                true,
            );
            return;
        }
        let target_pid = *req.args[2]
            .as_capability()
            .inner
            .downcast_ref::<u64>()
            .unwrap_or(&u64::MAX);

        let monitor_id = {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !st.procs.contains_key(&pid) {
                return;
            }
            if !st.mailboxes.contains_key(&mailbox_id) {
                Err(PROC_ERR_NOT_OWNER)
            } else if st.procs.get(&pid).is_some_and(|p| {
                p.outgoing_monitors.len() >= MO_LIMIT_PROCESS_MAX_MONITORS as usize
            }) {
                Err(PROC_ERR_TOO_MANY_MONITORS)
            } else {
                let id = st.next_monitor_id;
                st.next_monitor_id += 1;
                Ok(id)
            }
        };
        let monitor_id = match monitor_id {
            Ok(id) => id,
            Err(tag) => {
                self.finish_unit_enum_err(pid, req.dest_reg, req.result_ty, req.next_pc, tag, true);
                return;
            }
        };

        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let types = &self.file_for_gen(proc_gen).types;
        let ok_ty = types.get(req.result_ty).cases[0].fields[0].ty;
        let res = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let heap = proc.heap.as_heap();
            heap.alloc_capability(Capability::MonitorRef, ok_ty, Rc::new(monitor_id))
                .and_then(|v| heap.make_result(types, req.result_ty, Ok(v)))
        };
        let val = match res {
            Ok(v) => v,
            Err(_) => {
                self.handle_oom(pid);
                return;
            }
        };

        let mut wakes = Vec::new();
        {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !st.procs.contains_key(&pid) || !st.mailboxes.contains_key(&mailbox_id) {
                return;
            }
            if st.procs.contains_key(&target_pid) {
                st.monitors.insert(
                    monitor_id,
                    MonitorEntry {
                        watcher_pid: pid,
                        dest_mailbox_id: mailbox_id,
                        target_pid,
                    },
                );
                if let Some(watcher) = st.procs.get_mut(&pid) {
                    watcher.outgoing_monitors.insert(monitor_id);
                }
                if let Some(target) = st.procs.get_mut(&target_pid) {
                    target.incoming_monitors.insert(monitor_id);
                }
                if let Some(slot) = st.mailboxes.get_mut(&mailbox_id) {
                    slot.attached_monitors.insert(monitor_id);
                }
            } else {
                let reason = st
                    .last_exit_reasons
                    .get(&target_pid)
                    .cloned()
                    .unwrap_or(ExitReason::Killed);
                if let Err(overflow_pid) = st.try_enqueue_signal(
                    &mut wakes,
                    mailbox_id,
                    SignalKind::Down {
                        monitor_id,
                        target_pid,
                        reason,
                    },
                ) {
                    let mut q = VecDeque::new();
                    st.enqueue_overflow_victim(&mut wakes, &mut q, overflow_pid);
                    while let Some((vpid, vreason)) = q.pop_front() {
                        st.terminate_process(&mut wakes, vpid, vreason, self.hub.worker_count);
                    }
                }
            }
        }
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, val);
        self.deliver_split_wakes(wakes);
    }

    fn op_demonitor(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_some()
            && let Some(&monitor_id) = req.args[1].as_capability().inner.downcast_ref::<u64>()
        {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let allowed = st
                .monitors
                .get(&monitor_id)
                .is_none_or(|e| e.watcher_pid == pid);
            if allowed {
                if let Some(entry) = st.monitors.remove(&monitor_id) {
                    if let Some(w) = st.procs.get_mut(&entry.watcher_pid) {
                        w.outgoing_monitors.remove(&monitor_id);
                    }
                    if let Some(t) = st.procs.get_mut(&entry.target_pid) {
                        t.incoming_monitors.remove(&monitor_id);
                    }
                    if let Some(slot) = st.mailboxes.get_mut(&entry.dest_mailbox_id) {
                        slot.attached_monitors.remove(&monitor_id);
                    }
                }
                let owned = st
                    .procs
                    .get(&pid)
                    .map(|p| p.owned_mailboxes.clone())
                    .unwrap_or_default();
                for mbox_id in owned {
                    if let Some(slot) = st.mailboxes.get_mut(&mbox_id) {
                        let before = slot.queue.len();
                        slot.queue.retain(|item| {
                            !matches!(
                                item,
                                MailboxEntry::Signal(SignalKind::Down { monitor_id: id, .. })
                                    if *id == monitor_id
                            )
                        });
                        let removed = before.saturating_sub(slot.queue.len());
                        slot.signal_count = slot.signal_count.saturating_sub(removed);
                    }
                }
            }
        }
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
    }

    fn op_link(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_none() {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_ALIVE,
                true,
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
        let link_res = {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !st.procs.contains_key(&pid) {
                return;
            }
            if !st.procs.contains_key(&target_pid) {
                Err(PROC_ERR_NOT_ALIVE)
            } else {
                let already = st
                    .procs
                    .get(&pid)
                    .is_some_and(|p| p.links.contains(&target_pid));
                if !already {
                    let caller_full = st
                        .procs
                        .get(&pid)
                        .is_some_and(|p| p.links.len() >= MO_LIMIT_PROCESS_MAX_LINKS as usize);
                    let target_full = st
                        .procs
                        .get(&target_pid)
                        .is_some_and(|p| p.links.len() >= MO_LIMIT_PROCESS_MAX_LINKS as usize);
                    if caller_full || target_full {
                        Err(PROC_ERR_TOO_MANY_LINKS)
                    } else {
                        if let Some(c) = st.procs.get_mut(&pid) {
                            c.links.insert(target_pid);
                        }
                        if let Some(t) = st.procs.get_mut(&target_pid) {
                            t.links.insert(pid);
                        }
                        Ok(())
                    }
                } else {
                    Ok(())
                }
            }
        };
        match link_res {
            Ok(()) => self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc),
            Err(tag) => {
                self.finish_unit_enum_err(pid, req.dest_reg, req.result_ty, req.next_pc, tag, true);
            }
        }
    }

    fn op_unlink(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_some()
            && let Some(&target_pid) = req.args[1].as_capability().inner.downcast_ref::<u64>()
        {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(c) = st.procs.get_mut(&pid) {
                c.links.remove(&target_pid);
            }
            if let Some(t) = st.procs.get_mut(&target_pid) {
                t.links.remove(&pid);
            }
        }
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
    }

    fn op_stop(&mut self, pid: u64, req: ProcessOpRequest) {
        let timeout_us = req.args[2].as_duration();
        if timeout_us < 0 {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_INVALID_TIMEOUT,
                true,
            );
            return;
        }
        let Some(cap) = self.bind_processes_cap(&req.args[0]) else {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_ALIVE,
                true,
            );
            return;
        };
        let target_pid = *req.args[1]
            .as_capability()
            .inner
            .downcast_ref::<u64>()
            .unwrap_or(&u64::MAX);
        if target_pid == 0 {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
                true,
            );
            return;
        }

        enum StopAction {
            Err(u32),
            KillSelf,
            KillNow,
            GracefulWait { timer_id: u64, deadline: u64 },
            OverflowDone,
        }

        let mut wakes = Vec::new();
        let action = {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !st.procs.contains_key(&pid) {
                return;
            }
            let Some(target) = st.procs.get(&target_pid) else {
                drop(st);
                self.finish_unit_enum_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    PROC_ERR_NOT_ALIVE,
                    true,
                );
                return;
            };
            let allowed = target.budget.as_ref().is_some_and(|tb| cap.budget.owns(tb));
            if !allowed {
                StopAction::Err(PROC_ERR_NOT_OWNER)
            } else if target_pid == pid {
                StopAction::KillSelf
            } else {
                let trap_mbox = target
                    .active_trap_mailbox()
                    .filter(|id| st.mailboxes.contains_key(id));
                if let Some(mbox_id) = trap_mbox
                    && timeout_us > 0
                {
                    if let Err(overflow_pid) = st.try_enqueue_signal(
                        &mut wakes,
                        mbox_id,
                        SignalKind::Exit {
                            from_pid: pid,
                            reason: ExitReason::stopped("shutdown"),
                        },
                    ) {
                        let mut q = VecDeque::new();
                        st.enqueue_overflow_victim(&mut wakes, &mut q, overflow_pid);
                        while let Some((vpid, vreason)) = q.pop_front() {
                            st.terminate_process(&mut wakes, vpid, vreason, self.hub.worker_count);
                        }
                        StopAction::OverflowDone
                    } else {
                        let timer_id = st.next_timer_id;
                        st.next_timer_id += 1;
                        st.total_timers += 1;
                        let deadline = self.hub.now_us().saturating_add(timeout_us as u64);
                        if let Some(t) = st.procs.get_mut(&target_pid) {
                            t.stop_waiters.push(StopWaiter {
                                caller_pid: pid,
                                dest_reg: req.dest_reg,
                                result_ty: req.result_ty,
                                next_pc: req.next_pc,
                                timer_id,
                            });
                        }
                        if let Some(c) = st.procs.get_mut(&pid) {
                            c.wait = MetaWait::Stopping {
                                target_pid,
                                timer_id,
                            };
                        }
                        StopAction::GracefulWait { timer_id, deadline }
                    }
                } else {
                    StopAction::KillNow
                }
            }
        };

        match action {
            StopAction::Err(tag) => {
                self.finish_unit_enum_err(pid, req.dest_reg, req.result_ty, req.next_pc, tag, true);
            }
            StopAction::KillSelf => {
                self.terminate_in_hub(pid, ExitReason::Killed);
            }
            StopAction::KillNow => {
                self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
                self.terminate_in_hub(target_pid, ExitReason::Killed);
            }
            StopAction::OverflowDone => {
                self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
                self.deliver_split_wakes(wakes);
            }
            StopAction::GracefulWait { timer_id, deadline } => {
                self.timers.insert(
                    (deadline, timer_id),
                    LocalTimerEvent::StopEscalation { target_pid },
                );
                self.timer_deadlines.insert(timer_id, deadline);
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::Waiting(LocalWait::Stopping { timer_id });
                }
                self.deliver_split_wakes(wakes);
            }
        }
    }

    fn op_pid_alive(&mut self, pid: u64, req: ProcessOpRequest) {
        let alive = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<ProcessPid>()
            .is_some_and(|p| {
                if p.scheduler_id != self.hub.scheduler_id {
                    return false;
                }
                let st = self
                    .hub
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                st.mailboxes.contains_key(&p.mailbox_id) && st.procs.contains_key(&p.owner_pid)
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

    fn encode_for_target_gen(
        &self,
        sender_gen: u64,
        target_gen: u64,
        arg_ty: u32,
        val: &Value,
    ) -> Result<MessageEncoding, SavedError> {
        let sender_types = &self.file_for_gen(sender_gen).types;
        if sender_gen == target_gen {
            encode_message(
                sender_types,
                arg_ty,
                val,
                MO_LIMIT_PROCESS_MAX_MSG_BYTES as usize,
            )
            .map(MessageEncoding::SameGen)
        } else {
            encode_process_message(
                sender_types,
                arg_ty,
                val,
                MO_LIMIT_PROCESS_MAX_MSG_BYTES as usize,
            )
            .map(MessageEncoding::CrossGen)
        }
    }

    fn op_pid_send(&mut self, pid: u64, req: ProcessOpRequest) {
        let Some(&target) = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<ProcessPid>()
        else {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SEND_ERR_DEAD,
                true,
            );
            return;
        };
        if target.scheduler_id != self.hub.scheduler_id {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SEND_ERR_DEAD,
                true,
            );
            return;
        }
        let Some(sender_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let mut expected_gen = {
            let st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match st.mailboxes.get(&target.mailbox_id) {
                Some(m) => m.generation,
                None => {
                    drop(st);
                    self.finish_unit_enum_err(
                        pid,
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                        SEND_ERR_DEAD,
                        true,
                    );
                    return;
                }
            }
        };
        loop {
            let encoding = match self.encode_for_target_gen(
                sender_gen,
                expected_gen,
                req.arg_types[1],
                &req.args[1],
            ) {
                Ok(b) => b,
                Err(SavedError::TooLarge | SavedError::Depth | SavedError::Nodes) => {
                    self.finish_unit_enum_err(
                        pid,
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                        SEND_ERR_TOO_LARGE,
                        true,
                    );
                    return;
                }
                Err(_) => {
                    self.fail_bug(pid, "failed to encode process message");
                    return;
                }
            };
            let mut wakes = Vec::new();
            let send_res = {
                let mut st = self
                    .hub
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if !st.procs.contains_key(&pid) {
                    return;
                }
                match st.mailboxes.get(&target.mailbox_id) {
                    None => Ok(Err(SEND_ERR_DEAD)),
                    Some(m) if m.generation != expected_gen => Err(m.generation),
                    Some(m) if m.data_count >= m.capacity => Ok(Err(SEND_ERR_FULL)),
                    Some(_) => {
                        st.enqueue_data(&mut wakes, target.mailbox_id, pid, encoding);
                        Ok(Ok(()))
                    }
                }
            };
            match send_res {
                Err(actual_gen) => {
                    expected_gen = actual_gen;
                }
                Ok(Ok(())) => {
                    self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
                    self.deliver_split_wakes(wakes);
                    return;
                }
                Ok(Err(tag)) => {
                    self.finish_unit_enum_err(
                        pid,
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                        tag,
                        true,
                    );
                    return;
                }
            }
        }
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
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SEND_ERR_DEAD,
                true,
            );
            return;
        };
        if target.scheduler_id != self.hub.scheduler_id {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SEND_ERR_DEAD,
                true,
            );
            return;
        }
        let Some(sender_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let mut expected_gen = {
            let st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match st.mailboxes.get(&target.mailbox_id) {
                Some(m) => m.generation,
                None => {
                    drop(st);
                    self.finish_unit_enum_err(
                        pid,
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                        SEND_ERR_DEAD,
                        true,
                    );
                    return;
                }
            }
        };

        enum SendWaitRes {
            Retry(u64),
            Sent,
            Err(u32),
            Parked {
                waiter_id: u64,
                timer_id: u64,
                deadline: u64,
            },
        }

        loop {
            let encoding = match self.encode_for_target_gen(
                sender_gen,
                expected_gen,
                req.arg_types[1],
                &req.args[1],
            ) {
                Ok(b) => b,
                Err(SavedError::TooLarge | SavedError::Depth | SavedError::Nodes) => {
                    self.finish_unit_enum_err(
                        pid,
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                        SEND_ERR_TOO_LARGE,
                        true,
                    );
                    return;
                }
                Err(_) => {
                    self.fail_bug(pid, "failed to encode process message");
                    return;
                }
            };

            let mut wakes = Vec::new();
            let res = {
                let mut st = self
                    .hub
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if !st.procs.contains_key(&pid) {
                    return;
                }
                match st.mailboxes.get(&target.mailbox_id) {
                    None => SendWaitRes::Err(SEND_ERR_DEAD),
                    Some(m) if m.generation != expected_gen => SendWaitRes::Retry(m.generation),
                    Some(m) if m.data_count < m.capacity && m.send_waiters.is_empty() => {
                        st.enqueue_data(&mut wakes, target.mailbox_id, pid, encoding);
                        SendWaitRes::Sent
                    }
                    Some(_) if timeout_us == 0 => SendWaitRes::Err(SEND_ERR_FULL),
                    Some(_) => {
                        let waiter_id = st.next_waiter_id;
                        st.next_waiter_id += 1;
                        let timer_id = st.next_timer_id;
                        st.next_timer_id += 1;
                        st.total_timers += 1;
                        let deadline = self.hub.now_us().saturating_add(timeout_us as u64);
                        if let Some(slot) = st.mailboxes.get_mut(&target.mailbox_id) {
                            slot.send_waiters.push_back(SendWaiter {
                                waiter_id,
                                sender_pid: pid,
                                bytes: encoding,
                                dest_reg: req.dest_reg,
                                result_ty: req.result_ty,
                                next_pc: req.next_pc,
                                timer_id,
                            });
                        }
                        if let Some(sender) = st.procs.get_mut(&pid) {
                            sender.wait = MetaWait::SendWait {
                                mailbox_id: target.mailbox_id,
                                waiter_id,
                                timer_id,
                            };
                        }
                        SendWaitRes::Parked {
                            waiter_id,
                            timer_id,
                            deadline,
                        }
                    }
                }
            };

            match res {
                SendWaitRes::Retry(actual_gen) => {
                    expected_gen = actual_gen;
                }
                SendWaitRes::Sent => {
                    self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
                    self.deliver_split_wakes(wakes);
                    return;
                }
                SendWaitRes::Err(tag) => {
                    self.finish_unit_enum_err(
                        pid,
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                        tag,
                        true,
                    );
                    return;
                }
                SendWaitRes::Parked {
                    waiter_id,
                    timer_id,
                    deadline,
                } => {
                    self.timers.insert(
                        (deadline, timer_id),
                        LocalTimerEvent::SendWaitTimeout {
                            pid,
                            mailbox_id: target.mailbox_id,
                            waiter_id,
                            dest_reg: req.dest_reg,
                            result_ty: req.result_ty,
                            next_pc: req.next_pc,
                        },
                    );
                    self.timer_deadlines.insert(timer_id, deadline);
                    if let Some(proc) = self.procs.get_mut(&pid) {
                        proc.state = LocalProcState::Waiting(LocalWait::SendWait {
                            waiter_id,
                            timer_id,
                        });
                    }
                    return;
                }
            }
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
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                RECV_ERR_CLOSED,
                true,
            );
            return;
        };
        let mailbox_id = mbox.mailbox_id;
        if mbox.scheduler_id != self.hub.scheduler_id || mbox.owner_pid != pid {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                RECV_ERR_CLOSED,
                true,
            );
            return;
        }

        enum RecvAttempt {
            Closed,
            TimedOut,
            Got(MailboxEntry),
            Parked { timer_id: u64, deadline: u64 },
        }

        let mut wakes = Vec::new();
        let attempt = {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !st.procs.contains_key(&pid) {
                return;
            }
            if !st.mailboxes.contains_key(&mailbox_id) {
                RecvAttempt::Closed
            } else if let Some(entry) =
                pop_shared_entry(&mut st.mailboxes, mailbox_id, want_signals)
            {
                if matches!(entry, MailboxEntry::Data { .. }) {
                    st.drain_send_waiters(&mut wakes, mailbox_id);
                }
                RecvAttempt::Got(entry)
            } else if timeout_us == 0 {
                RecvAttempt::TimedOut
            } else {
                let timer_id = st.next_timer_id;
                st.next_timer_id += 1;
                st.total_timers += 1;
                let deadline = self.hub.now_us().saturating_add(timeout_us as u64);
                if let Some(slot) = st.mailboxes.get_mut(&mailbox_id) {
                    slot.recv_waiter = Some(RecvWaiter {
                        want_signals,
                        dest_reg: req.dest_reg,
                        result_ty: req.result_ty,
                        next_pc: req.next_pc,
                        timer_id,
                    });
                }
                if let Some(owner) = st.procs.get_mut(&pid) {
                    owner.wait = MetaWait::Receive {
                        mailbox_id,
                        timer_id,
                    };
                }
                RecvAttempt::Parked { timer_id, deadline }
            }
        };

        match attempt {
            RecvAttempt::Closed => {
                self.finish_unit_enum_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    RECV_ERR_CLOSED,
                    true,
                );
            }
            RecvAttempt::TimedOut => {
                self.finish_unit_enum_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    RECV_ERR_TIMED_OUT,
                    true,
                );
            }
            RecvAttempt::Got(entry) => {
                self.deliver_split_wakes(wakes);
                self.decode_and_complete_receive(
                    pid,
                    want_signals,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    entry,
                    true,
                );
            }
            RecvAttempt::Parked { timer_id, deadline } => {
                self.timers.insert(
                    (deadline, timer_id),
                    LocalTimerEvent::ReceiveTimeout {
                        pid,
                        mailbox_id,
                        dest_reg: req.dest_reg,
                        result_ty: req.result_ty,
                        next_pc: req.next_pc,
                    },
                );
                self.timer_deadlines.insert(timer_id, deadline);
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::Waiting(LocalWait::Receive { timer_id });
                }
            }
        }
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
        let mut wakes = Vec::new();
        let popped = {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let entry = pop_shared_entry(&mut st.mailboxes, mailbox_id, want_signals);
            if matches!(entry, Some(MailboxEntry::Data { .. })) {
                st.drain_send_waiters(&mut wakes, mailbox_id);
            }
            (entry, st.mailboxes.contains_key(&mailbox_id))
        };
        self.deliver_split_wakes(wakes);
        let (entry, still_open) = popped;
        let Some(entry) = entry else {
            let tag = if still_open {
                RECV_ERR_TIMED_OUT
            } else {
                RECV_ERR_CLOSED
            };
            self.finish_unit_enum_err(pid, dest_reg, result_ty, next_pc, tag, false);
            return self.procs.contains_key(&pid);
        };
        self.decode_and_complete_receive(
            pid,
            want_signals,
            dest_reg,
            result_ty,
            next_pc,
            entry,
            false,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "completing receive threads process id, receive mode, destination register/type/pc, entry, and ready-push flag"
    )]
    fn decode_and_complete_receive(
        &mut self,
        pid: u64,
        want_signals: bool,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        entry: MailboxEntry,
        push_ready: bool,
    ) -> bool {
        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return false;
        };
        let file = self.file_for_gen(proc_gen);
        let built = {
            let Some(proc) = self.procs.get(&pid) else {
                return false;
            };
            decode_received_entry(
                proc.heap.as_heap(),
                &file.types,
                result_ty,
                want_signals,
                entry,
            )
        };
        match built {
            Ok(val) => {
                let file = self.code_server.file_for(proc_gen);
                if let Some(proc) = self.procs.get_mut(&pid) {
                    complete_host_op_local(file, proc, dest_reg, next_pc, val);
                    if push_ready {
                        self.ready.push_back(pid);
                    }
                }
                true
            }
            Err(SavedError::Memory) => {
                self.handle_oom(pid);
                false
            }
            Err(_) => {
                self.fail_bug(pid, "failed to decode process message");
                false
            }
        }
    }

    fn op_mailbox_trap_exits(&mut self, pid: u64, req: ProcessOpRequest) {
        let Some(mbox) = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
        else {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
                true,
            );
            return;
        };
        let mailbox_id = mbox.mailbox_id;
        if mbox.scheduler_id != self.hub.scheduler_id || mbox.owner_pid != pid {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
                true,
            );
            return;
        }
        let enabled = req.args[1].as_bool();
        let ok = {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !st.procs.contains_key(&pid) || !st.mailboxes.contains_key(&mailbox_id) {
                false
            } else {
                if let Some(meta) = st.procs.get_mut(&pid) {
                    meta.trap_exits_mailboxes.retain(|&id| id != mailbox_id);
                    if enabled {
                        meta.trap_exits_mailboxes.push(mailbox_id);
                    }
                }
                true
            }
        };
        if ok {
            self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
        } else {
            self.finish_unit_enum_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
                true,
            );
        }
    }

    fn op_mailbox_len(&mut self, pid: u64, req: ProcessOpRequest) {
        let len = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
            .filter(|m| m.scheduler_id == self.hub.scheduler_id && m.owner_pid == pid)
            .map_or(0, |m| {
                let st = self
                    .hub
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                st.mailboxes
                    .get(&m.mailbox_id)
                    .map_or(0, |slot| slot.data_count as i64)
            });
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Int(len));
    }

    fn op_mailbox_close(&mut self, pid: u64, req: ProcessOpRequest) {
        if let Some(mbox) = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
            && mbox.scheduler_id == self.hub.scheduler_id
            && mbox.owner_pid == pid
        {
            mbox.closed.set(true);
            let mut wakes = Vec::new();
            {
                let mut st = self
                    .hub
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                st.close_mailbox(&mut wakes, mbox.mailbox_id);
            }
            self.deliver_split_wakes(wakes);
        }
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
    }

    fn op_http_accept_spawn(&mut self, pid: u64, req: ProcessOpRequest) {
        let timeout_us = req.args[2].as_duration();
        if timeout_us < 0 {
            self.handle_host_error(
                pid,
                HostError::Bug {
                    reason: "negative timeout duration",
                    detail: None,
                },
            );
            return;
        }
        let Some(cap) = self.bind_processes_cap(&req.args[1]) else {
            self.finish_http_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                &HttpServerErr::ConnectionClosed,
            );
            return;
        };
        if is_fake_listener(&req.args[0]) {
            self.finish_http_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                &HttpServerErr::ConnectionClosed,
            );
            return;
        }
        let child_heap_limit = self.hub.root_limits.heap_size;
        let Some(parent_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let parent_file = self.code_server.file_for(parent_gen);
        let seed_res = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            WorkerClosureSeed::snapshot(
                proc.heap.as_heap(),
                parent_file,
                self.host,
                &req.args[3],
                child_heap_limit,
            )
        };
        let seed_opt = match seed_res {
            Ok(s) => Some(s),
            Err(SpawnSeedError::ChildOutOfMemory) => None,
            Err(SpawnSeedError::OutOfMemory) => {
                self.handle_oom(pid);
                return;
            }
            Err(_) => {
                self.finish_http_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    &HttpServerErr::ProtocolError(
                        "handler closure cannot cross process boundary".to_string(),
                    ),
                );
                return;
            }
        };

        let at_cap = {
            let st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.live_children >= MO_LIMIT_PROCESS_MAX_CHILDREN as usize || !cap.budget.can_reserve()
        };
        if at_cap {
            if timeout_us > 0 {
                let backoff_us = (timeout_us as u64).min(5_000);
                let deadline = self.hub.now_us().saturating_add(backoff_us);
                let timer_id = self.schedule_timer(
                    deadline,
                    LocalTimerEvent::HttpCapacityBackoff {
                        pid,
                        dest_reg: req.dest_reg,
                        result_ty: req.result_ty,
                        next_pc: req.next_pc,
                    },
                );
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::Waiting(LocalWait::HttpBackoff { timer_id });
                }
                return;
            }
            self.finish_http_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                &HttpServerErr::TooManyConnections,
            );
            return;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let Some(work) = prepare_real_accept(
            &req.args[0],
            Duration::from_micros(timeout_us as u64),
            Arc::clone(&cancel),
        ) else {
            self.finish_http_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                &HttpServerErr::ConnectionClosed,
            );
            return;
        };
        let io_id = {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let id = st.next_io_id;
            st.next_io_id += 1;
            id
        };
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.state = LocalProcState::Waiting(LocalWait::HttpAccept {
                io_id,
                cancel,
                budget: Arc::clone(&cap.budget),
                seed: seed_opt,
                child_heap_limit,
                dest_reg: req.dest_reg,
                result_ty: req.result_ty,
                next_pc: req.next_pc,
            });
        }
        self.hub
            .submit_io(self.worker_id, pid, io_id, BlockingIoWork::from_http(work));
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "completing an HTTP accept forwards budget, seed, destination register/type/pc, and IO result"
    )]
    fn finish_real_http_accept(
        &mut self,
        pid: u64,
        budget: Arc<ChildBudget>,
        seed_opt: Option<WorkerClosureSeed>,
        child_heap_limit: usize,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        done: BlockingIoDone,
    ) {
        let accepted = match done.into_http_accept() {
            Ok(Ok(acc)) => acc,
            Ok(Err(err)) => {
                self.finish_http_err(pid, dest_reg, result_ty, next_pc, &err);
                return;
            }
            Err(err) => {
                self.handle_host_error(pid, err);
                return;
            }
        };

        let Some(parent_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let remote_seed = match seed_opt {
            None => Ok(None),
            Some(seed) => match seed.try_into_send() {
                Ok(s) => Ok(Some(s)),
                Err(local) => Err(local),
            },
        };
        let can_queue_remote = remote_seed.is_ok() && self.hub.try_reserve_spawn_slot();

        let child_pid = {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !st.procs.contains_key(&pid) {
                drop(st);
                if can_queue_remote {
                    self.hub.release_spawn_slot();
                }
                return;
            }
            if st.live_children >= MO_LIMIT_PROCESS_MAX_CHILDREN as usize || !budget.try_reserve() {
                None
            } else {
                let cpid = st.next_pid;
                st.next_pid += 1;
                st.live_children += 1;
                if parent_gen != st.current_gen.id {
                    st.old_process_count += 1;
                }
                let child_swap_pending = parent_gen != st.current_gen.id;
                st.procs.insert(
                    cpid,
                    ProcMeta {
                        generation: parent_gen,
                        code_swap_pending: child_swap_pending,
                        owner_worker: if can_queue_remote {
                            None
                        } else {
                            Some(self.worker_id)
                        },
                        owned_mailboxes: Vec::new(),
                        trap_exits_mailboxes: Vec::new(),
                        links: BTreeSet::new(),
                        outgoing_monitors: BTreeSet::new(),
                        incoming_monitors: BTreeSet::new(),
                        stop_waiters: Vec::new(),
                        budget: Some(Arc::clone(&budget)),
                        wait: MetaWait::None,
                        pending_events: VecDeque::new(),
                    },
                );
                Some(cpid)
            }
        };
        let Some(child_pid) = child_pid else {
            if can_queue_remote {
                self.hub.release_spawn_slot();
            }
            self.finish_http_err(
                pid,
                dest_reg,
                result_ty,
                next_pc,
                &HttpServerErr::TooManyConnections,
            );
            return;
        };

        let types = &self.file_for_gen(parent_gen).types;
        let ok_pid_ty = types.get(result_ty).cases[0].fields[0].ty;
        let parent_res = {
            let Some(proc) = self.procs.get(&pid) else {
                if can_queue_remote {
                    self.hub.release_spawn_slot();
                }
                self.rollback_unstarted_http_child(child_pid, &budget);
                return;
            };
            let heap = proc.heap.as_heap();
            heap.alloc_capability(Capability::ProcessId, ok_pid_ty, Rc::new(child_pid))
                .and_then(|v| heap.make_result(types, result_ty, Ok(v)))
        };
        let parent_val = match parent_res {
            Ok(v) => v,
            Err(_) => {
                if can_queue_remote {
                    self.hub.release_spawn_slot();
                }
                self.rollback_unstarted_http_child(child_pid, &budget);
                self.handle_oom(pid);
                return;
            }
        };
        self.finish_op_ok(pid, dest_reg, next_pc, parent_val);

        if can_queue_remote {
            let send_seed = match remote_seed {
                Ok(s) => s,
                Err(_) => unreachable!("can_queue_remote implies remote_seed is Ok"),
            };
            self.hub.push_spawn_job_reserved(SpawnJob {
                pid: child_pid,
                generation: parent_gen,
                child_heap_limit,
                kind: SpawnKind::HttpExchange {
                    accepted,
                    seed: send_seed,
                },
            });
            return;
        }

        let child_limits = Limits {
            stack_size: self.hub.root_limits.stack_size,
            call_depth: self.hub.root_limits.call_depth,
            heap_size: child_heap_limit,
        };
        let child_heap = Heap::new_with_hash_key(child_heap_limit, self.hub.root_hash_key);
        let init = match remote_seed {
            Ok(None) => Err(ExitReason::OutOfMemory),
            Ok(Some(seed)) => self.init_send_http_child_stack(
                parent_gen,
                seed,
                &child_heap,
                child_limits,
                accepted,
            ),
            Err(local_seed) => self.init_local_http_child_stack(
                parent_gen,
                local_seed,
                &child_heap,
                child_limits,
                accepted,
            ),
        };
        match init {
            Ok((stack, stack_bytes)) => {
                self.procs.insert(
                    child_pid,
                    LocalProc {
                        generation: parent_gen,
                        heap: ProcHeap::Owned(child_heap),
                        limits: child_limits,
                        stack,
                        stack_bytes,
                        state: LocalProcState::Runnable,
                    },
                );
                self.ready.push_back(child_pid);
            }
            Err(reason) => self.terminate_in_hub(child_pid, reason),
        }
    }

    fn deliver_split_wakes(&mut self, wakes: Vec<(usize, WorkerEvent)>) {
        let mut local = Vec::new();
        let mut remote = Vec::new();
        for (w, ev) in wakes {
            if w == self.worker_id {
                local.push(ev);
            } else {
                remote.push((w, ev));
            }
        }
        self.hub.deliver_wakes(remote);
        for ev in local {
            self.apply_worker_event(ev);
        }
    }

    fn finish_op_ok(&mut self, pid: u64, dest_reg: u32, next_pc: u32, val: Value) {
        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let file = self.code_server.file_for(proc_gen);
        if let Some(proc) = self.procs.get_mut(&pid) {
            complete_host_op_local(file, proc, dest_reg, next_pc, val);
            self.ready.push_back(pid);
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
        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let types = &self.file_for_gen(proc_gen).types;
        let res = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            proc.heap
                .as_heap()
                .make_result(types, result_ty, Ok(Value::Unit))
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
        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let file = self.file_for_gen(proc_gen);
        let types = &file.types;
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
                let file = self.code_server.file_for(proc_gen);
                if let Some(proc) = self.procs.get_mut(&pid) {
                    complete_host_op_local(file, proc, dest_reg, next_pc, val);
                    if push_ready {
                        self.ready.push_back(pid);
                    }
                }
            }
            Err(_) => self.handle_oom(pid),
        }
    }

    fn finish_http_err(
        &mut self,
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        err: &HttpServerErr,
    ) {
        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let types = &self.file_for_gen(proc_gen).types;
        let val = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            make_http_err(proc.heap.as_heap(), types, result_ty, err)
        };
        match val {
            Ok(v) => self.finish_op_ok(pid, dest_reg, next_pc, v),
            Err(e) => self.handle_host_error(pid, e),
        }
    }

    fn rollback_unstarted_child(
        &mut self,
        parent_pid: u64,
        child_pid: u64,
        mailbox_id: u64,
        budget: &Arc<ChildBudget>,
    ) {
        let mut wakes = Vec::new();
        {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(dead) = st.procs.remove(&child_pid) {
                st.live_children = st.live_children.saturating_sub(1);
                budget.release();
                if dead.generation != st.current_gen.id {
                    st.release_old_process_slot(&mut wakes, self.hub.worker_count);
                }
            }
            st.mailboxes.remove(&mailbox_id);
            if let Some(parent) = st.procs.get_mut(&parent_pid) {
                parent.links.remove(&child_pid);
            }
        }
        self.deliver_split_wakes(wakes);
    }

    fn rollback_unstarted_http_child(&mut self, child_pid: u64, budget: &Arc<ChildBudget>) {
        let mut wakes = Vec::new();
        {
            let mut st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(dead) = st.procs.remove(&child_pid) {
                st.live_children = st.live_children.saturating_sub(1);
                budget.release();
                if dead.generation != st.current_gen.id {
                    st.release_old_process_slot(&mut wakes, self.hub.worker_count);
                }
            }
        }
        self.deliver_split_wakes(wakes);
    }

    fn handle_oom(&mut self, pid: u64) {
        if pid == 0 {
            let defect = self.build_proc_defect(
                0,
                "running out of memory".to_string(),
                Some("--max-heap"),
                self.hub.root_limits.heap_size,
                None,
            );
            self.root_outcome = Some(ControlledOutcome::Stopped(defect));
        } else {
            self.terminate_in_hub(pid, ExitReason::OutOfMemory);
        }
    }

    fn fail_bug(&mut self, pid: u64, reason: &str) {
        if pid == 0 {
            let defect = self.build_proc_defect(0, reason.to_string(), None, 0, None);
            self.root_outcome = Some(ControlledOutcome::Stopped(defect));
        } else {
            self.terminate_in_hub(pid, ExitReason::stopped(reason));
        }
    }

    fn handle_host_error(&mut self, pid: u64, err: HostError) {
        if pid == 0 {
            let defect = match err {
                HostError::OutOfMemory {
                    value_bytes_limit: false,
                } => self.build_proc_defect(
                    0,
                    "running out of memory".to_string(),
                    Some("--max-heap"),
                    self.hub.root_limits.heap_size,
                    None,
                ),
                HostError::OutOfMemory {
                    value_bytes_limit: true,
                } => self.build_proc_defect(
                    0,
                    "running out of memory: MO_LIMIT_VALUE_BYTES".to_string(),
                    None,
                    0,
                    None,
                ),
                HostError::Bug { reason, detail } => {
                    self.build_proc_defect(0, reason.to_string(), None, 0, detail)
                }
                HostError::Internal { reason } => {
                    self.build_proc_defect(0, reason.to_string(), None, 0, None)
                }
                HostError::UnimplementedCapability(cap) => self.build_proc_defect(
                    0,
                    format!("unimplemented capability: {}", cap.name()),
                    None,
                    0,
                    None,
                ),
            };
            self.root_outcome = Some(ControlledOutcome::Stopped(defect));
        } else {
            let reason = match err {
                HostError::OutOfMemory { .. } => ExitReason::OutOfMemory,
                HostError::Bug { reason, .. } | HostError::Internal { reason } => {
                    ExitReason::stopped(reason)
                }
                HostError::UnimplementedCapability(cap) => {
                    ExitReason::stopped(format!("unimplemented capability: {}", cap.name()))
                }
            };
            self.terminate_in_hub(pid, reason);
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
        build_defect_from_stack(
            self.file_for_gen(proc.generation),
            &proc.stack,
            reason,
            limit_name,
            limit,
            detail,
        )
    }

    fn shutdown_local_procs(&mut self) {
        let procs = std::mem::take(&mut self.procs);
        for (_, mut proc) in procs {
            self.cancel_local_wait(&mut proc.state);
            drop(proc);
        }
        self.drain_dropped_mailboxes();
    }
}

fn pop_shared_entry(
    mailboxes: &mut HashMap<u64, SharedMailbox>,
    mailbox_id: u64,
    want_signals: bool,
) -> Option<MailboxEntry> {
    let slot = mailboxes.get_mut(&mailbox_id)?;
    if want_signals {
        let entry = slot.queue.pop_front()?;
        match entry {
            MailboxEntry::Data { .. } => {
                slot.data_count = slot.data_count.saturating_sub(1);
            }
            MailboxEntry::Signal(_) => {
                slot.signal_count = slot.signal_count.saturating_sub(1);
            }
        }
        return Some(entry);
    }
    let pos = slot
        .queue
        .iter()
        .position(|item| matches!(item, MailboxEntry::Data { .. }))?;
    let entry = slot.queue.remove(pos)?;
    slot.data_count = slot.data_count.saturating_sub(1);
    Some(entry)
}

#[expect(
    clippy::expect_used,
    reason = "process completing a host operation always has an active call frame"
)]
fn complete_host_op_local(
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

pub(super) fn run_from_single_core<'a, 'k, 'f>(
    sched: &mut Scheduler<'a, 'k, 'f>,
    initial_pid: u64,
    initial_req: ProcessOpRequest,
) -> ControlledOutcome {
    let worker_count = sched.scheduler_workers.max(2);
    let mut coord_procs = HashMap::new();
    let mut local_procs = HashMap::new();

    for (pid, proc) in sched.procs.drain() {
        let ProcessVm {
            generation,
            code_swap_pending,
            heap,
            limits,
            stack,
            stack_bytes,
            owned_mailboxes,
            trap_exits_mailboxes,
            links,
            outgoing_monitors,
            incoming_monitors,
            stop_waiters,
            budget,
            ..
        } = proc;
        coord_procs.insert(
            pid,
            ProcMeta {
                generation,
                code_swap_pending,
                owner_worker: Some(0),
                owned_mailboxes,
                trap_exits_mailboxes,
                links,
                outgoing_monitors,
                incoming_monitors,
                stop_waiters,
                budget,
                wait: MetaWait::None,
                pending_events: VecDeque::new(),
            },
        );
        local_procs.insert(
            pid,
            LocalProc {
                generation,
                heap,
                limits,
                stack,
                stack_bytes,
                state: LocalProcState::Runnable,
            },
        );
    }

    let mut coord_mailboxes = HashMap::new();
    for (id, slot) in sched.mailboxes.drain() {
        coord_mailboxes.insert(
            id,
            SharedMailbox {
                owner_pid: slot.owner_pid,
                generation: slot.generation,
                msg_ty: slot.msg_ty,
                capacity: slot.capacity,
                queue: slot.queue,
                data_count: slot.data_count,
                signal_count: slot.signal_count,
                send_waiters: slot.send_waiters,
                recv_waiter: slot.recv_waiter,
                attached_monitors: slot.attached_monitors,
            },
        );
    }

    let worker_idle = vec![false; worker_count];
    let shared_cur = SharedCodeGen::from_generation(sched.code_server.current());
    let shared_old = sched.code_server.old().map(SharedCodeGen::from_generation);

    let coord = CoordState {
        current_gen: Arc::clone(&shared_cur),
        old_gen: shared_old.clone(),
        old_process_count: sched.old_process_count,
        pending_drain: sched.pending_drain.take(),
        procs: coord_procs,
        mailboxes: coord_mailboxes,
        monitors: std::mem::take(&mut sched.monitors),
        last_exit_reasons: std::mem::take(&mut sched.last_exit_reasons),
        exit_history_order: std::mem::take(&mut sched.exit_history_order),
        bound_caps: std::mem::take(&mut sched.bound_caps),
        live_children: sched.live_children,
        next_pid: sched.next_pid,
        next_mailbox_id: sched.next_mailbox_id,
        next_monitor_id: sched.next_monitor_id,
        next_timer_id: sched.next_timer_id,
        next_waiter_id: sched.next_waiter_id,
        next_io_id: sched.next_io_id,
        worker_idle,
        busy_workers: worker_count,
        total_timers: 0,
        total_in_flight_io: 0,
    };

    let mut spawn_deques = Vec::with_capacity(worker_count);
    let mut wakes = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        spawn_deques.push(Mutex::new(VecDeque::new()));
        wakes.push(WorkerWake::new());
    }

    let hub = Arc::new(Hub {
        scheduler_id: sched.scheduler_id,
        worker_count,
        root_limits: sched.root_limits,
        root_hash_key: sched.root_hash_key,
        start: Instant::now(),
        state: Mutex::new(coord),
        spawn_deques,
        pending_spawns: AtomicUsize::new(0),
        pending_events: Arc::new(AtomicUsize::new(0)),
        total_steps: AtomicU64::new(sched.total_steps),
        next_spawn_rr: AtomicUsize::new(1),
        idle_mask: AtomicU64::new(0),
        shutdown: AtomicBool::new(false),
        cancel: Arc::new(AtomicBool::new(false)),
        wakes: Arc::new(wakes),
        io_pool: Mutex::new(None),
    });

    let upgrade_rx = sched.upgrade_rx.take();
    if let Some(ref rx) = upgrade_rx {
        let wakes_for_upgrade = Arc::clone(&hub.wakes);
        rx.wake.set_waker(move || {
            wakes_for_upgrade[0].nudge();
        });
    }

    let worker_host: Option<Arc<WorkerHost>> = sched.host.fork_worker_host().map(Arc::new);

    let mut handles = Vec::with_capacity(worker_count - 1);
    for wid in 1..worker_count {
        let Some(wh) = worker_host.as_ref().map(Arc::clone) else {
            let mut st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !st.worker_idle[wid] {
                st.worker_idle[wid] = true;
                st.busy_workers = st.busy_workers.saturating_sub(1);
            }
            continue;
        };
        let h = Arc::clone(&hub);
        let cur_s = Arc::clone(&shared_cur);
        let old_s = shared_old.clone();
        let limits = sched.root_limits;
        match thread::Builder::new()
            .name(format!("mo-sched-{wid}"))
            .spawn(move || {
                let Ok(cur_img) =
                    Image::init_worker(Arc::clone(&cur_s.file), Arc::clone(&cur_s.decoded), limits)
                else {
                    let mut st = h.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if !st.worker_idle[wid] {
                        st.worker_idle[wid] = true;
                        st.busy_workers = st.busy_workers.saturating_sub(1);
                    }
                    return;
                };
                let cur_gen = CodeGeneration::from_shared(&cur_s, cur_img);
                let old_gen = old_s.and_then(|os| {
                    Image::init_worker(Arc::clone(&os.file), Arc::clone(&os.decoded), limits)
                        .ok()
                        .map(|img| CodeGeneration::from_shared(&os, img))
                });
                let worker_cs = CodeServer::from_generations(cur_gen, old_gen);
                let Ok(mut worker_host_ctx) = wh.start(Arc::clone(&h.cancel)) else {
                    let mut st = h.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if !st.worker_idle[wid] {
                        st.worker_idle[wid] = true;
                        st.busy_workers = st.busy_workers.saturating_sub(1);
                    }
                    return;
                };
                let mut rt = WorkerRuntime {
                    worker_id: wid,
                    hub: h,
                    code_server: worker_cs,
                    upgrade_rx: None,
                    host: &mut worker_host_ctx,
                    keep_running: None,
                    procs: HashMap::new(),
                    ready: VecDeque::new(),
                    dropped_mailboxes: Rc::new(RefCell::new(Vec::new())),
                    timers: BTreeMap::new(),
                    timer_deadlines: HashMap::new(),
                    root_outcome: None,
                    idle_marked: false,
                };
                let _ = rt.run_loop();
                rt.shutdown_local_procs();
            }) {
            Ok(handle) => handles.push(handle),
            Err(_) => {
                let mut st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
                if !st.worker_idle[wid] {
                    st.worker_idle[wid] = true;
                    st.busy_workers = st.busy_workers.saturating_sub(1);
                }
            }
        }
    }

    let mut root_rt = WorkerRuntime {
        worker_id: 0,
        hub: Arc::clone(&hub),
        code_server: sched.code_server.clone_shallow(),
        upgrade_rx,
        host: sched.host,
        keep_running: sched.keep_running.take(),
        procs: local_procs,
        ready: std::mem::take(&mut sched.ready_queue),
        dropped_mailboxes: Rc::clone(&sched.dropped_mailboxes),
        timers: BTreeMap::new(),
        timer_deadlines: HashMap::new(),
        root_outcome: None,
        idle_marked: false,
    };

    root_rt.handle_process_op(initial_pid, initial_req);
    let outcome = root_rt
        .run_loop()
        .unwrap_or(ControlledOutcome::Returned(Value::Unit));

    if matches!(outcome, ControlledOutcome::Returned(_))
        && root_rt
            .host
            .http_drain_flag()
            .is_some_and(|d| d.load(Ordering::Acquire))
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let live = {
                let st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
                st.live_children
            };
            if live == 0 {
                break;
            }
            root_rt.drain_dropped_mailboxes();
            root_rt.drain_inbox_events();
            root_rt.fire_due_timers();
            if let Some(pid) = root_rt.ready.pop_front()
                && pid != 0
                && root_rt.procs.contains_key(&pid)
            {
                root_rt.run_process_slice(pid);
                continue;
            }
            if let Some(job) = hub.steal_spawn_job(0) {
                root_rt.claim_and_materialize(job);
                continue;
            }
            hub.wakes[0].wait(Some(Duration::from_millis(5)));
        }
    }

    if let Some(rx) = root_rt.upgrade_rx.take() {
        rx.wake.clear_waker();
    }
    hub.cancel.store(true, Ordering::Release);
    hub.shutdown.store(true, Ordering::SeqCst);
    for wake in hub.wakes.iter().skip(1) {
        wake.nudge();
    }
    for handle in handles {
        let _ = handle.join();
    }
    root_rt.shutdown_local_procs();
    let child_pids: Vec<u64> = {
        let st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.procs.keys().copied().filter(|&p| p != 0).collect()
    };
    for cpid in child_pids {
        root_rt.terminate_in_hub(cpid, ExitReason::Killed);
    }
    let root_mboxes: Vec<u64> = {
        let st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.procs
            .get(&0)
            .map(|p| p.owned_mailboxes.clone())
            .unwrap_or_default()
    };
    {
        let mut wakes = Vec::new();
        let mut st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
        for mbox_id in root_mboxes {
            st.close_mailbox(&mut wakes, mbox_id);
        }
    }
    let pool = hub
        .io_pool
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    drop(pool);

    let bound_caps = {
        let mut st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut st.bound_caps)
    };
    sched.bound_caps = bound_caps;
    sched.keep_running = root_rt.keep_running.take();
    sched.total_steps = hub.total_steps.load(Ordering::Acquire);
    sched.live_children = 0;

    outcome
}
