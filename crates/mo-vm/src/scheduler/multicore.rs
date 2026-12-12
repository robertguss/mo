mod events;
mod http;
mod mailboxes;
mod processes;
mod spawning;
mod upgrades;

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
    MO_DEFAULT_STACK_SIZE, MO_LIMIT_PROCESS_EXIT_HISTORY, MO_LIMIT_PROCESS_IO_WORKERS,
    MO_LIMIT_PROCESS_MAILBOX_SIGNALS, MO_LIMIT_PROCESS_MAX_CHILDREN, MO_LIMIT_PROCESS_MAX_LINKS,
    MO_LIMIT_PROCESS_MAX_MAILBOX, MO_LIMIT_PROCESS_MAX_MAILBOXES, MO_LIMIT_PROCESS_MAX_MONITORS,
    MO_LIMIT_PROCESS_MAX_MSG_BYTES, MO_LIMIT_PROCESS_REDUCTIONS, MO_LIMIT_SCHEDULER_SPAWN_QUEUE,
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

use super::mailbox::{commit_mailbox_transcode, decode_received_entry, validate_mailbox_transcode};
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
    active_main_pid: u64,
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
            if dead_pid == self.active_main_pid {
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
            if let Some(budget) = dead.budget.take() {
                self.live_children = self.live_children.saturating_sub(1);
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
        if overflow_pid == self.active_main_pid {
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
    engine: crate::Engine,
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

struct WorkerRuntime<'a, 'h, 'k, 'f> {
    worker_id: usize,
    hub: Arc<Hub>,
    code_server: CodeServer<'a>,
    upgrade_rx: Option<CodeUpgradeReceiver>,
    host: &'h mut HostContext,
    keep_running: Option<&'k mut (dyn FnMut() -> bool + 'f)>,
    procs: HashMap<u64, LocalProc<'a>>,
    active_main_pid: u64,
    ready: VecDeque<u64>,
    dropped_mailboxes: Rc<RefCell<Vec<u64>>>,
    timers: BTreeMap<(u64, u64), LocalTimerEvent>,
    timer_deadlines: HashMap<u64, u64>,
    root_outcome: Option<ControlledOutcome>,
    idle_marked: bool,
}

impl WorkerRuntime<'_, '_, '_, '_> {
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
        if old_shared.is_none() && self.code_server.has_old() {
            self.code_server.reclaim_old();
        }
        if self.code_server.current_id() == cur_shared.id {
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
                if !self.procs.contains_key(&self.active_main_pid) {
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
                    self.active_main_pid,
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
                #[cfg(feature = "jit")]
                native: img.native_for(self.hub.engine),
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
        if self.worker_id == 0 && pid == self.active_main_pid {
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
        let res = finish_blocking_io(proc.heap.as_heap(), &file.types, *pending, completion.done);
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
        if self.worker_id == 0 && pid == self.active_main_pid {
            let defect = self.build_proc_defect(
                pid,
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
        if self.worker_id == 0 && pid == self.active_main_pid {
            let defect = self.build_proc_defect(pid, reason.to_string(), None, 0, None);
            self.root_outcome = Some(ControlledOutcome::Stopped(defect));
        } else {
            self.terminate_in_hub(pid, ExitReason::stopped(reason));
        }
    }

    fn handle_host_error(&mut self, pid: u64, err: HostError) {
        if self.worker_id == 0 && pid == self.active_main_pid {
            let defect = match err {
                HostError::OutOfMemory {
                    value_bytes_limit: false,
                } => self.build_proc_defect(
                    pid,
                    "running out of memory".to_string(),
                    Some("--max-heap"),
                    self.hub.root_limits.heap_size,
                    None,
                ),
                HostError::OutOfMemory {
                    value_bytes_limit: true,
                } => self.build_proc_defect(
                    pid,
                    "running out of memory: MO_LIMIT_VALUE_BYTES".to_string(),
                    None,
                    0,
                    None,
                ),
                HostError::Bug { reason, detail } => {
                    self.build_proc_defect(pid, reason.to_string(), None, 0, detail)
                }
                HostError::Internal { reason } => {
                    self.build_proc_defect(pid, reason.to_string(), None, 0, None)
                }
                HostError::UnimplementedCapability(cap) => self.build_proc_defect(
                    pid,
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
        active_main_pid: sched.active_main_pid,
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
        engine: sched.engine,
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
            .stack_size(MO_DEFAULT_STACK_SIZE as usize / 2)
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
                drop(cur_s);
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
                    active_main_pid: 0,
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

    drop(shared_cur);
    drop(shared_old);
    let mut root_rt = WorkerRuntime {
        worker_id: 0,
        hub: Arc::clone(&hub),
        code_server: std::mem::take(&mut sched.code_server),
        upgrade_rx,
        host: sched.host,
        keep_running: sched.keep_running.take(),
        procs: local_procs,
        active_main_pid: sched.active_main_pid,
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
                && pid != root_rt.active_main_pid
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
    let final_main_pid = root_rt.active_main_pid;
    let child_pids: Vec<u64> = {
        let st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.procs
            .keys()
            .copied()
            .filter(|&p| p != final_main_pid)
            .collect()
    };
    for cpid in child_pids {
        root_rt.terminate_in_hub(cpid, ExitReason::Killed);
    }
    let root_mboxes: Vec<u64> = {
        let st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.procs
            .get(&final_main_pid)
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
    sched.code_server = root_rt.code_server;
    sched.keep_running = root_rt.keep_running.take();
    sched.total_steps = hub.total_steps.load(Ordering::Acquire);
    sched.live_children = 0;

    outcome
}
