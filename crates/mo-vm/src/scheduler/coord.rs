use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use mo_def::limits::{MO_LIMIT_PROCESS_EXIT_HISTORY, MO_LIMIT_PROCESS_MAILBOX_SIGNALS};
use mo_heap::HeapBudget;

use crate::code_server::SharedCodeGen;

use super::sim::SimDriver;
use super::types::{
    ChargedExitReason, ExitReason, MailboxEntry, MailboxSlot, MessageEncoding, MetaWait,
    MonitorEntry, PendingDrain, ProcMeta, ProcessesCap, SignalKind, WorkerEvent,
};

pub(crate) struct CoordState {
    pub(crate) root_budget: HeapBudget,
    pub(crate) current_gen_id: u64,
    pub(crate) has_old_gen: bool,
    pub(crate) shared_current_gen: Option<Arc<SharedCodeGen>>,
    pub(crate) shared_old_gen: Option<Arc<SharedCodeGen>>,
    pub(crate) old_process_count: usize,
    pub(crate) pending_drain: Option<PendingDrain>,
    pub(crate) procs: HashMap<u64, ProcMeta>,
    pub(crate) active_main_pid: u64,
    pub(crate) mailboxes: HashMap<u64, MailboxSlot>,
    pub(crate) monitors: HashMap<u64, MonitorEntry>,
    pub(crate) last_exit_reasons: HashMap<u64, ChargedExitReason>,
    pub(crate) exit_history_order: VecDeque<u64>,
    pub(crate) bound_caps: Vec<Weak<ProcessesCap>>,
    pub(crate) live_children: usize,
    pub(crate) next_pid: u64,
    pub(crate) next_mailbox_id: u64,
    pub(crate) next_monitor_id: u64,
    pub(crate) next_waiter_id: u64,
    pub(crate) worker_idle: Vec<bool>,
    pub(crate) busy_workers: usize,
}

impl CoordState {
    pub(crate) fn new(current_gen_id: u64, max_workers: usize, root_budget: HeapBudget) -> Self {
        let slots = max_workers.max(1);
        let mut worker_idle = vec![true; slots];
        worker_idle[0] = false;
        let mut procs = HashMap::new();
        procs.insert(
            0,
            ProcMeta::new(current_gen_id, Some(0), Vec::new(), BTreeSet::new(), None),
        );
        Self {
            root_budget,
            current_gen_id,
            has_old_gen: false,
            shared_current_gen: None,
            shared_old_gen: None,
            old_process_count: 0,
            pending_drain: None,
            procs,
            active_main_pid: 0,
            mailboxes: HashMap::new(),
            monitors: HashMap::new(),
            last_exit_reasons: HashMap::new(),
            exit_history_order: VecDeque::new(),
            bound_caps: Vec::new(),
            live_children: 0,
            next_pid: 1,
            next_mailbox_id: 1,
            next_monitor_id: 1,
            next_waiter_id: 1,
            worker_idle,
            busy_workers: 1,
        }
    }

    pub(crate) fn take_for_sim(&mut self) -> Self {
        let budget = self.root_budget.clone();
        std::mem::replace(self, Self::new(self.current_gen_id, 1, budget))
    }

    pub(crate) fn track_bound_cap(&mut self, cap: &Arc<ProcessesCap>) {
        if self.bound_caps.len() >= 64 {
            self.bound_caps.retain(|w| w.strong_count() > 0);
        }
        let ptr = Arc::as_ptr(cap);
        if !self.bound_caps.iter().any(|w| w.as_ptr() == ptr) {
            self.bound_caps.push(Arc::downgrade(cap));
        }
    }

    pub(crate) fn reset_bound_caps(&mut self, scheduler_id: u64) {
        for weak in self.bound_caps.drain(..) {
            if let Some(cap) = weak.upgrade() {
                let _ = cap.scheduler_id.compare_exchange(
                    scheduler_id,
                    0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
        }
    }

    pub(crate) fn record_exit_reason(&mut self, pid: u64, reason: ExitReason) {
        if self.last_exit_reasons.len() >= MO_LIMIT_PROCESS_EXIT_HISTORY as usize
            && let Some(oldest) = self.exit_history_order.pop_front()
        {
            self.last_exit_reasons.remove(&oldest);
        }
        let charged = ChargedExitReason::charge(&self.root_budget, reason);
        self.last_exit_reasons.insert(pid, charged);
        self.exit_history_order.push_back(pid);
    }

    pub(crate) fn queue_event(
        &mut self,
        wakes: &mut Vec<(usize, WorkerEvent)>,
        pid: u64,
        ev: WorkerEvent,
    ) {
        let Some(meta) = self.procs.get_mut(&pid) else {
            return;
        };
        if let Some(w) = meta.owner_worker {
            wakes.push((w, ev));
        } else {
            meta.pending_events.push_back(ev);
        }
    }

    pub(crate) fn pop_mailbox_entry(
        &mut self,
        mailbox_id: u64,
        want_signals: bool,
        sim: Option<&mut SimDriver>,
    ) -> Option<MailboxEntry> {
        let slot = self.mailboxes.get_mut(&mailbox_id)?;
        let can_reorder =
            sim.as_ref().is_some_and(|s| s.config.enable_reorder) && slot.queue.len() > 1;
        if !can_reorder {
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
            && let Some(sim) = sim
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
        match entry {
            MailboxEntry::Data { .. } => {
                slot.data_count = slot.data_count.saturating_sub(1);
            }
            MailboxEntry::Signal(_) => {
                slot.signal_count = slot.signal_count.saturating_sub(1);
            }
        }
        Some(entry)
    }

    pub(crate) fn is_supervised(&self, pid: u64) -> bool {
        if pid == self.active_main_pid {
            return false;
        }
        let Some(proc) = self.procs.get(&pid) else {
            return false;
        };
        !proc.links.is_empty()
            && proc.links.iter().all(|linked_pid| {
                self.procs
                    .get(linked_pid)
                    .is_some_and(|p| p.active_trap_mailbox().is_some())
            })
    }

    pub(crate) fn should_inject_message_crash(
        &self,
        pid: u64,
        mailbox_id: u64,
        sim: Option<&mut SimDriver>,
    ) -> bool {
        if pid == self.active_main_pid {
            return false;
        }
        let Some(sim) = sim else {
            return false;
        };
        if sim.config.crash_rate_pct == 0 {
            return false;
        }
        if !sim.config.crash_unsupervised && !self.is_supervised(pid) {
            return false;
        }
        let roll = (sim.next_u64() % 100) as u8;
        if roll < sim.config.crash_rate_pct
            && sim
                .try_inject_fault(|| format!("crash(p{pid},m{mailbox_id})"))
                .is_some()
        {
            sim.log(format!("crash p{pid} m{mailbox_id}"));
            return true;
        }
        false
    }

    pub(crate) fn enqueue_data(
        &mut self,
        wakes: &mut Vec<(usize, WorkerEvent)>,
        mailbox_id: u64,
        sender_pid: u64,
        bytes: MessageEncoding,
        sim: Option<&mut SimDriver>,
    ) {
        let Some(slot) = self.mailboxes.get_mut(&mailbox_id) else {
            return;
        };
        slot.queue.push_back(MailboxEntry::Data {
            sender: sender_pid,
            bytes,
        });
        slot.data_count += 1;
        if let Some(sim) = sim {
            sim.log(format!("send p{sender_pid}->m{mailbox_id}"));
            if sim.config.duplicate_rate_pct > 0 && slot.data_count < slot.capacity {
                let roll = (sim.next_u64() % 100) as u8;
                if roll < sim.config.duplicate_rate_pct
                    && sim
                        .try_inject_fault(|| format!("duplicate(m{mailbox_id},from=p{sender_pid})"))
                        .is_some()
                    && let Some(MailboxEntry::Data { bytes: orig, .. }) = slot.queue.back()
                    && let Ok(dup_bytes) = orig.try_clone()
                {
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
            if let Some(owner) = self.procs.get_mut(&owner_pid)
                && matches!(
                    owner.wait,
                    MetaWait::Receive { timer_id, .. } if timer_id == waiter.timer_id
                )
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

    pub(crate) fn try_enqueue_signal(
        &mut self,
        wakes: &mut Vec<(usize, WorkerEvent)>,
        mailbox_id: u64,
        signal: SignalKind,
    ) -> Result<(), u64> {
        let Some(slot) = self.mailboxes.get_mut(&mailbox_id) else {
            return Ok(());
        };
        let owner_pid = slot.owner_pid;
        if slot.signal_count >= MO_LIMIT_PROCESS_MAILBOX_SIGNALS as usize {
            return Err(owner_pid);
        }
        slot.queue.push_back(MailboxEntry::Signal(signal));
        slot.signal_count += 1;
        let wake = if slot.recv_waiter.as_ref().is_some_and(|w| w.want_signals) {
            slot.recv_waiter.take()
        } else {
            None
        };
        if let Some(waiter) = wake {
            if let Some(owner) = self.procs.get_mut(&owner_pid)
                && matches!(
                    owner.wait,
                    MetaWait::Receive { timer_id, .. } if timer_id == waiter.timer_id
                )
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

    pub(crate) fn drain_send_waiters(
        &mut self,
        wakes: &mut Vec<(usize, WorkerEvent)>,
        mailbox_id: u64,
        mut sim: Option<&mut SimDriver>,
    ) {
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
                    p.wait,
                    MetaWait::SendWait { waiter_id, .. } if waiter_id == next_waiter.waiter_id
                )
            });
            if !valid {
                continue;
            }
            if let Some(sender) = self.procs.get_mut(&next_waiter.sender_pid) {
                sender.wait = MetaWait::None;
            }
            self.enqueue_data(
                wakes,
                mailbox_id,
                next_waiter.sender_pid,
                next_waiter.bytes,
                sim.as_deref_mut(),
            );
            self.queue_event(
                wakes,
                next_waiter.sender_pid,
                WorkerEvent::SendWaitDone {
                    pid: next_waiter.sender_pid,
                    waiter_id: next_waiter.waiter_id,
                    timer_id: next_waiter.timer_id,
                    dest_reg: next_waiter.dest_reg,
                    result_ty: next_waiter.result_ty,
                    next_pc: next_waiter.next_pc,
                    ok: true,
                },
            );
        }
    }

    pub(crate) fn close_mailbox(&mut self, wakes: &mut Vec<(usize, WorkerEvent)>, mailbox_id: u64) {
        let Some(mut slot) = self.mailboxes.remove(&mailbox_id) else {
            return;
        };
        slot.closed.store(true, Ordering::Release);
        if let Some(owner) = self.procs.get_mut(&slot.owner_pid) {
            owner.owned_mailboxes.retain(|&id| id != mailbox_id);
            owner.trap_exits_mailboxes.retain(|&id| id != mailbox_id);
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
            if let Some(owner) = self.procs.get_mut(&slot.owner_pid)
                && matches!(
                    owner.wait,
                    MetaWait::Receive { timer_id, .. } if timer_id == waiter.timer_id
                )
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
        while let Some(waiter) = slot.send_waiters.pop_front() {
            let is_waiting = self.procs.get(&waiter.sender_pid).is_some_and(|p| {
                matches!(
                    p.wait,
                    MetaWait::SendWait { waiter_id, .. } if waiter_id == waiter.waiter_id
                )
            });
            if is_waiting {
                if let Some(sender) = self.procs.get_mut(&waiter.sender_pid) {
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

    pub(crate) fn terminate_process(
        &mut self,
        wakes: &mut Vec<(usize, WorkerEvent)>,
        initial_pid: u64,
        initial_reason: ExitReason,
        active_workers: usize,
        mut sim: Option<&mut SimDriver>,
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
            }
            let Some(mut dead) = self.procs.remove(&dead_pid) else {
                continue;
            };
            let dead_gen = dead.generation;
            self.record_exit_reason(dead_pid, reason.clone());
            if let Some(sim) = sim.as_deref_mut() {
                sim.log(format!("exit p{dead_pid} reason={}", reason.describe()));
                sim.code_swap_sent.remove(&dead_pid);
            }
            if let Some(budget) = dead.budget.take() {
                self.live_children = self.live_children.saturating_sub(1);
                budget.release();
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
                    let charged = ChargedExitReason::charge(&self.root_budget, reason.clone());
                    if let Err(overflow_pid) = self.try_enqueue_signal(
                        wakes,
                        entry.dest_mailbox_id,
                        SignalKind::Down {
                            monitor_id: mon_id,
                            target_pid: dead_pid,
                            reason: charged,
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
                    let charged = ChargedExitReason::charge(&self.root_budget, reason.clone());
                    if let Err(overflow_pid) = self.try_enqueue_signal(
                        wakes,
                        mbox_id,
                        SignalKind::Exit {
                            from_pid: dead_pid,
                            reason: charged,
                        },
                    ) {
                        self.enqueue_overflow_victim(wakes, &mut queue, overflow_pid);
                    }
                } else if reason != ExitReason::Normal {
                    queue.push_back((linked_pid, reason.clone()));
                }
            }
            if let Some(w) = dead.owner_worker {
                wakes.push((w, WorkerEvent::DropLocalProc { pid: dead_pid }));
            }
            if dead_gen != self.current_gen_id {
                self.release_old_process_slot(wakes, active_workers);
            }
        }
    }

    pub(crate) fn enqueue_overflow_victim(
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

    pub(crate) fn release_old_process_slot(
        &mut self,
        wakes: &mut Vec<(usize, WorkerEvent)>,
        active_workers: usize,
    ) {
        self.old_process_count = self.old_process_count.saturating_sub(1);
        if self.old_process_count == 0 && self.has_old_gen {
            self.has_old_gen = false;
            self.shared_old_gen = None;
            for wid in 0..active_workers {
                wakes.push((wid, WorkerEvent::ReclaimOld));
            }
        }
    }

    pub(crate) fn pinned_old_pids(&self) -> Vec<u64> {
        let mut pids: Vec<u64> = self
            .procs
            .iter()
            .filter(|(_, meta)| meta.generation != self.current_gen_id)
            .map(|(&pid, _)| pid)
            .collect();
        pids.sort_unstable();
        pids
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn bound_caps_prunes_dead_weak_refs_and_resets_live_caps() {
        let mut st = CoordState::new(0, 1, HeapBudget::new(1024 * 1024));
        for _ in 0..200 {
            let dead = Arc::new(ProcessesCap {
                scheduler_id: AtomicU64::new(7),
                simulated_seed: None,
                budget: super::super::types::ChildBudget::root(),
            });
            st.track_bound_cap(&dead);
        }
        let live = Arc::new(ProcessesCap {
            scheduler_id: AtomicU64::new(7),
            simulated_seed: None,
            budget: super::super::types::ChildBudget::root(),
        });
        st.track_bound_cap(&live);
        st.track_bound_cap(&live);
        assert!(
            st.bound_caps.len() <= 65,
            "dead weak refs were not pruned: {}",
            st.bound_caps.len()
        );
        st.reset_bound_caps(7);
        assert_eq!(live.scheduler_id.load(Ordering::Acquire), 0);
        assert!(st.bound_caps.is_empty());
    }
}
