use std::collections::BTreeSet;
use std::rc::Rc;

use mo_bytecode::Capability;
use mo_bytecode::types::TypeTable;
use mo_def::limits::MO_LIMIT_PROCESS_MAILBOX_SIGNALS;
use mo_heap::saved::{
    SavedError, check_process_message_schema, decode_message, decode_process_message,
};
use mo_heap::{Heap, HeapError, Value};

use crate::ControlledOutcome;
use crate::swap_state::SwapStateError;

use super::sim::SchedulerDriver;
use super::types::{
    EXIT_TAG_CODE_PURGED, EXIT_TAG_KILLED, EXIT_TAG_NORMAL, EXIT_TAG_OOM, EXIT_TAG_SIMULATED_CRASH,
    EXIT_TAG_STOPPED, EXIT_TAG_WORK_LIMIT, ExitReason, INBOX_TAG_CODE_SWAP, INBOX_TAG_DOWN,
    INBOX_TAG_EXIT, INBOX_TAG_MESSAGE, MailboxEntry, MessageEncoding, ProcState, RECV_ERR_CLOSED,
    RECV_ERR_TIMED_OUT, SEND_ERR_DEAD, SignalKind, WaitState,
};
use super::{Scheduler, complete_host_op};

impl Scheduler<'_, '_, '_> {
    pub(super) fn has_ready_entry(&self, mailbox_id: u64, want_signals: bool) -> bool {
        let Some(slot) = self.mailboxes.get(&mailbox_id) else {
            return false;
        };
        if want_signals {
            !slot.queue.is_empty()
        } else {
            slot.data_count > 0
        }
    }

    pub(super) fn pop_mailbox_entry(
        &mut self,
        mailbox_id: u64,
        want_signals: bool,
    ) -> Option<MailboxEntry> {
        let slot = self.mailboxes.get_mut(&mailbox_id)?;
        let can_reorder = matches!(
            &self.driver,
            SchedulerDriver::Simulated(sim) if sim.config.enable_reorder
        );
        if !can_reorder || slot.queue.len() <= 1 {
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

    pub(super) fn is_supervised(&self, pid: u64) -> bool {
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

    pub(super) fn should_inject_message_crash(&mut self, pid: u64, mailbox_id: u64) -> bool {
        if pid == self.active_main_pid {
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

    pub(super) fn complete_pending_receive(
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
        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return false;
        };
        let Some(gen_slot) = self.code_server.get(proc_gen) else {
            self.fail_internal(pid, "missing code generation for receive");
            return false;
        };
        let types = &gen_slot.file().types;
        let built = {
            let Some(proc) = self.procs.get(&pid) else {
                return false;
            };
            decode_received_entry(proc.heap.as_heap(), types, result_ty, want_signals, entry)
        };
        match built {
            Ok(val) => {
                if let Some(gen_slot) = self.code_server.get(proc_gen)
                    && let Some(proc) = self.procs.get_mut(&pid)
                {
                    complete_host_op(gen_slot.file(), proc, dest_reg, next_pc, val);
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

    pub(super) fn enqueue_data(
        &mut self,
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

    pub(super) fn try_enqueue_signal(
        &mut self,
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
        Ok(())
    }

    pub(super) fn enqueue_signal(&mut self, mailbox_id: u64, signal: SignalKind) {
        if let Err(owner_pid) = self.try_enqueue_signal(mailbox_id, signal) {
            self.handle_signal_overflow(owner_pid);
        }
    }

    pub(super) fn handle_signal_overflow(&mut self, owner_pid: u64) {
        if owner_pid == self.active_main_pid {
            if self.root_outcome.is_none() {
                let defect = self.build_proc_defect(
                    owner_pid,
                    "mailbox signal queue limit exceeded".to_string(),
                    None,
                    MO_LIMIT_PROCESS_MAILBOX_SIGNALS as usize,
                    None,
                );
                self.root_outcome = Some(ControlledOutcome::Stopped(defect));
            }
        } else {
            self.terminate_process(owner_pid, ExitReason::OutOfMemory);
        }
    }

    pub(super) fn drain_send_waiters(&mut self, mailbox_id: u64) {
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

    pub(super) fn drain_dropped_mailboxes(&mut self) {
        let dropped: Vec<u64> = self.dropped_mailboxes.borrow_mut().drain(..).collect();
        for mailbox_id in dropped {
            self.close_mailbox(mailbox_id);
        }
    }

    pub(super) fn close_mailbox(&mut self, mailbox_id: u64) {
        let Some(mut slot) = self.mailboxes.remove(&mailbox_id) else {
            return;
        };
        slot.closed.set(true);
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
}

fn decode_encoded_message(
    heap: &Heap,
    types: &TypeTable,
    msg_ty: u32,
    bytes: &MessageEncoding,
) -> Result<Value, SavedError> {
    match bytes {
        MessageEncoding::SameGen(raw) => decode_message(heap, types, msg_ty, raw),
        MessageEncoding::CrossGen(raw) => decode_process_message(heap, types, msg_ty, raw),
    }
}

pub(super) fn decode_received_entry(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    want_signals: bool,
    entry: MailboxEntry,
) -> Result<Value, SavedError> {
    if !want_signals {
        let MailboxEntry::Data { bytes, .. } = entry else {
            unreachable!("receive only pops Data");
        };
        let msg_ty = types.get(result_ty).cases[0].fields[0].ty;
        let msg = decode_encoded_message(heap, types, msg_ty, &bytes)?;
        return heap
            .make_result(types, result_ty, Ok(msg))
            .map_err(|_| SavedError::Memory);
    }
    let item_ty = types.get(result_ty).cases[0].fields[0].ty;
    let item_def = types.get(item_ty);
    let item = match entry {
        MailboxEntry::Data { bytes, .. } => {
            let msg_ty = item_def.cases[0].fields[0].ty;
            let msg = decode_encoded_message(heap, types, msg_ty, &bytes)?;
            heap.make_case(types, item_ty, INBOX_TAG_MESSAGE, vec![msg])
                .map_err(|_| SavedError::Memory)?
        }
        MailboxEntry::Signal(SignalKind::Down {
            monitor_id, reason, ..
        }) => {
            let mon_ty = item_def.cases[1].fields[0].ty;
            let reason_ty = item_def.cases[1].fields[1].ty;
            let mon = heap
                .alloc_capability(Capability::MonitorRef, mon_ty, Rc::new(monitor_id))
                .map_err(|_| SavedError::Memory)?;
            let r = build_exit_reason(heap, types, reason_ty, &reason)
                .map_err(|_| SavedError::Memory)?;
            heap.make_case(types, item_ty, INBOX_TAG_DOWN, vec![mon, r])
                .map_err(|_| SavedError::Memory)?
        }
        MailboxEntry::Signal(SignalKind::Exit { from_pid, reason }) => {
            let from_ty = item_def.cases[2].fields[0].ty;
            let reason_ty = item_def.cases[2].fields[1].ty;
            let from = heap
                .alloc_capability(Capability::ProcessId, from_ty, Rc::new(from_pid))
                .map_err(|_| SavedError::Memory)?;
            let r = build_exit_reason(heap, types, reason_ty, &reason)
                .map_err(|_| SavedError::Memory)?;
            heap.make_case(types, item_ty, INBOX_TAG_EXIT, vec![from, r])
                .map_err(|_| SavedError::Memory)?
        }
        MailboxEntry::Signal(SignalKind::CodeSwap) => heap
            .make_case(types, item_ty, INBOX_TAG_CODE_SWAP, Vec::new())
            .map_err(|_| SavedError::Memory)?,
    };
    heap.make_result(types, result_ty, Ok(item))
        .map_err(|_| SavedError::Memory)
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
        ExitReason::CodePurged => {
            heap.make_case(types, reason_ty, EXIT_TAG_CODE_PURGED, Vec::new())
        }
    }
}

fn validate_encoded_for_swap(
    bytes: &MessageEncoding,
    slot_gen: u64,
    cur_gen: u64,
    old_msg_ty: u32,
    cur_msg_schema: &[u8],
) -> Result<(), SwapStateError> {
    match bytes {
        MessageEncoding::SameGen(raw) => {
            if slot_gen != cur_gen {
                if raw.len() < 8 || &raw[..4] != b"MOMS" {
                    return Err(SwapStateError::SchemaMismatch);
                }
                let ty = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
                if ty != old_msg_ty {
                    return Err(SwapStateError::SchemaMismatch);
                }
            }
            Ok(())
        }
        MessageEncoding::CrossGen(raw) => check_process_message_schema(raw, cur_msg_schema)
            .map_err(|_| SwapStateError::SchemaMismatch),
    }
}

pub(super) fn validate_mailbox_transcode(
    queue: &std::collections::VecDeque<MailboxEntry>,
    send_waiters: &std::collections::VecDeque<super::types::SendWaiter>,
    slot_gen: u64,
    cur_gen: u64,
    old_msg_ty: u32,
    cur_msg_schema: &[u8],
) -> Result<(), SwapStateError> {
    for entry in queue {
        if let MailboxEntry::Data { bytes, .. } = entry {
            validate_encoded_for_swap(bytes, slot_gen, cur_gen, old_msg_ty, cur_msg_schema)?;
        }
    }
    for waiter in send_waiters {
        validate_encoded_for_swap(&waiter.bytes, slot_gen, cur_gen, old_msg_ty, cur_msg_schema)?;
    }
    Ok(())
}

pub(super) fn commit_mailbox_transcode(
    queue: &mut std::collections::VecDeque<MailboxEntry>,
    send_waiters: &mut std::collections::VecDeque<super::types::SendWaiter>,
    slot_gen: u64,
    cur_gen: u64,
    cur_msg_ty: u32,
) {
    if slot_gen != cur_gen {
        let new_ty_bytes = cur_msg_ty.to_le_bytes();
        for entry in queue.iter_mut() {
            if let MailboxEntry::Data {
                bytes: MessageEncoding::SameGen(raw),
                ..
            } = entry
            {
                raw[4..8].copy_from_slice(&new_ty_bytes);
            }
        }
        for waiter in send_waiters.iter_mut() {
            if let MessageEncoding::SameGen(raw) = &mut waiter.bytes {
                raw[4..8].copy_from_slice(&new_ty_bytes);
            }
        }
    }
}
