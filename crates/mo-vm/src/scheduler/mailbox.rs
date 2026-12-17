use std::collections::VecDeque;
use std::rc::Rc;

use mo_bytecode::Capability;
use mo_bytecode::types::TypeTable;
use mo_heap::saved::{
    SavedError, check_process_message_schema, decode_message, decode_process_message,
};
use mo_heap::{Heap, HeapError, Value};

use crate::swap_state::SwapStateError;

use super::types::{
    EXIT_TAG_CODE_PURGED, EXIT_TAG_KILLED, EXIT_TAG_NORMAL, EXIT_TAG_OOM, EXIT_TAG_SIMULATED_CRASH,
    EXIT_TAG_STOPPED, EXIT_TAG_WORK_LIMIT, ExitReason, INBOX_TAG_CODE_SWAP, INBOX_TAG_DOWN,
    INBOX_TAG_EXIT, INBOX_TAG_MESSAGE, MailboxEntry, MessageEncoding, RECV_ERR_CLOSED,
    RECV_ERR_TIMED_OUT, SendWaiter, SignalKind,
};
use super::{WorkerRuntime, complete_host_op};

impl WorkerRuntime<'_, '_, '_> {
    pub(super) fn complete_pending_receive(
        &mut self,
        pid: u64,
        mailbox_id: u64,
        want_signals: bool,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
    ) -> bool {
        enum PopOutcome {
            Empty { still_open: bool },
            Crashed,
            Entry(MailboxEntry),
        }

        let active_workers = self.driver.active_workers();
        let mut wakes = Vec::new();
        let outcome = self.driver.with_coord(|st, mut sim| {
            let Some(entry) = st.pop_mailbox_entry(mailbox_id, want_signals, sim.as_deref_mut())
            else {
                return PopOutcome::Empty {
                    still_open: st.mailboxes.contains_key(&mailbox_id),
                };
            };
            if matches!(entry, MailboxEntry::Data { .. })
                && st.should_inject_message_crash(pid, mailbox_id, sim.as_deref_mut())
            {
                st.terminate_process(
                    &mut wakes,
                    pid,
                    ExitReason::SimulatedCrash,
                    active_workers,
                    sim,
                );
                return PopOutcome::Crashed;
            }
            if matches!(entry, MailboxEntry::Data { .. }) {
                st.drain_send_waiters(&mut wakes, mailbox_id, sim.as_deref_mut());
            }
            if let Some(sim) = sim {
                sim.log(format!("recv p{pid} m{mailbox_id}"));
            }
            PopOutcome::Entry(entry)
        });
        self.deliver_wakes(wakes);

        match outcome {
            PopOutcome::Crashed => false,
            PopOutcome::Empty { still_open } => {
                let err_tag = if still_open {
                    RECV_ERR_TIMED_OUT
                } else {
                    RECV_ERR_CLOSED
                };
                self.write_recv_err_no_push(pid, dest_reg, result_ty, next_pc, err_tag);
                self.procs.contains_key(&pid)
            }
            PopOutcome::Entry(entry) => self.decode_and_complete_receive(
                pid,
                want_signals,
                dest_reg,
                result_ty,
                next_pc,
                entry,
                false,
            ),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "completing receive threads process id, receive mode, destination register/type/pc, entry, and ready-push flag"
    )]
    pub(super) fn decode_and_complete_receive(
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
                let file = self.code_server.file_for(proc_gen);
                if let Some(proc) = self.procs.get_mut(&pid) {
                    complete_host_op(file, proc, dest_reg, next_pc, val);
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
                self.fail_internal(pid, "failed to decode process message");
                false
            }
        }
    }

    pub(super) fn drain_dropped_mailboxes(&mut self) {
        let dropped: Vec<u64> = self.dropped_mailboxes.borrow_mut().drain(..).collect();
        if dropped.is_empty() {
            return;
        }
        let mut wakes = Vec::new();
        self.driver.with_coord(|st, _| {
            for mailbox_id in dropped {
                st.close_mailbox(&mut wakes, mailbox_id);
            }
        });
        self.deliver_wakes(wakes);
    }

    pub(super) fn close_mailbox(&mut self, mailbox_id: u64) {
        let mut wakes = Vec::new();
        self.driver.with_coord(|st, _| {
            st.close_mailbox(&mut wakes, mailbox_id);
        });
        self.deliver_wakes(wakes);
    }
}

fn decode_encoded_message(
    heap: &Heap,
    types: &TypeTable,
    msg_ty: u32,
    bytes: &MessageEncoding,
) -> Result<Value, SavedError> {
    match bytes {
        MessageEncoding::SameGen(raw) => decode_message(heap, types, msg_ty, raw.as_slice()),
        MessageEncoding::CrossGen(raw) => {
            decode_process_message(heap, types, msg_ty, raw.as_slice())
        }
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
            let r = build_exit_reason(heap, types, reason_ty, &reason.reason)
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
            let r = build_exit_reason(heap, types, reason_ty, &reason.reason)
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
                let slice = raw.as_slice();
                if slice.len() < 8 || &slice[..4] != b"MOMS" {
                    return Err(SwapStateError::SchemaMismatch);
                }
                let ty = u32::from_le_bytes([slice[4], slice[5], slice[6], slice[7]]);
                if ty != old_msg_ty {
                    return Err(SwapStateError::SchemaMismatch);
                }
            }
            Ok(())
        }
        MessageEncoding::CrossGen(raw) => {
            check_process_message_schema(raw.as_slice(), cur_msg_schema)
                .map_err(|_| SwapStateError::SchemaMismatch)
        }
    }
}

pub(super) fn validate_mailbox_transcode(
    queue: &VecDeque<MailboxEntry>,
    send_waiters: &VecDeque<SendWaiter>,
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
    queue: &mut VecDeque<MailboxEntry>,
    send_waiters: &mut VecDeque<SendWaiter>,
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
                raw.as_mut_slice()[4..8].copy_from_slice(&new_ty_bytes);
            }
        }
        for waiter in send_waiters.iter_mut() {
            if let MessageEncoding::SameGen(raw) = &mut waiter.bytes {
                raw.as_mut_slice()[4..8].copy_from_slice(&new_ty_bytes);
            }
        }
    }
}
