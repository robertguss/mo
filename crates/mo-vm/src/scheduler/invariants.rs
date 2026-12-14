use mo_def::limits::{
    MO_LIMIT_PROCESS_MAILBOX_SIGNALS, MO_LIMIT_PROCESS_MAX_CHILDREN, MO_LIMIT_PROCESS_MAX_MAILBOXES,
};

use crate::ControlledOutcome;

use super::Scheduler;
use super::sim::SchedulerDriver;
use super::types::{MailboxEntry, MailboxSlot, ProcState, ProcessVm, WaitState};

impl Scheduler<'_, '_, '_> {
    pub(super) fn maybe_verify_invariants(&mut self) {
        let verify = matches!(
            &self.driver,
            SchedulerDriver::Simulated(sim) if sim.config.verify_invariants
        );
        if !verify || self.root_outcome.is_some() {
            return;
        }
        if let Err(msg) = self.check_invariants() {
            let defect = self.build_proc_defect(
                0,
                format!("internal error: scheduler invariant violated: {msg}"),
                None,
                0,
                None,
            );
            self.root_outcome = Some(ControlledOutcome::Stopped(defect));
        }
    }

    pub(super) fn check_invariants(&self) -> Result<(), String> {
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
        let actual_children = self.procs.values().filter(|p| p.budget.is_some()).count();
        if actual_children != self.live_children {
            return Err(format!(
                "live_children mismatch: tracked={}, actual={actual_children}",
                self.live_children
            ));
        }
        let current_gen = self.code_server.current_id();
        let actual_old = self
            .procs
            .values()
            .filter(|p| p.generation != current_gen)
            .count();
        if actual_old != self.old_process_count {
            return Err(format!(
                "old_process_count mismatch: tracked={}, actual={actual_old}",
                self.old_process_count
            ));
        }
        if self.old_process_count == 0 && self.code_server.has_old() {
            return Err("code_server retained old generation with zero old processes".to_string());
        }
        if self.old_process_count > 0 && !self.code_server.has_old() {
            return Err("code_server missing old generation with live old processes".to_string());
        }
        if self.timers.len() != self.timer_deadlines.len() {
            return Err(format!(
                "timer table mismatch: timers={}, deadlines={}",
                self.timers.len(),
                self.timer_deadlines.len()
            ));
        }

        let mut mbox_ids: Vec<u64> = self.mailboxes.keys().copied().collect();
        mbox_ids.sort_unstable();
        for mbox_id in mbox_ids {
            self.check_mailbox_invariant(mbox_id, &self.mailboxes[&mbox_id])?;
        }

        let mut mon_ids: Vec<u64> = self.monitors.keys().copied().collect();
        mon_ids.sort_unstable();
        for mon_id in mon_ids {
            let entry = &self.monitors[&mon_id];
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

        let mut pids: Vec<u64> = self.procs.keys().copied().collect();
        pids.sort_unstable();
        for pid in pids {
            self.check_proc_invariant(pid, &self.procs[&pid])?;
        }
        Ok(())
    }

    fn check_mailbox_invariant(&self, mbox_id: u64, slot: &MailboxSlot) -> Result<(), String> {
        let mut actual_data = 0usize;
        let mut actual_signals = 0usize;
        for entry in &slot.queue {
            match entry {
                MailboxEntry::Data { .. } => actual_data += 1,
                MailboxEntry::Signal(_) => actual_signals += 1,
            }
        }
        if actual_data != slot.data_count {
            return Err(format!(
                "mailbox {mbox_id} data_count mismatch: tracked={}, actual={actual_data}",
                slot.data_count
            ));
        }
        if actual_signals != slot.signal_count {
            return Err(format!(
                "mailbox {mbox_id} signal_count mismatch: tracked={}, actual={actual_signals}",
                slot.signal_count
            ));
        }
        if slot.signal_count > MO_LIMIT_PROCESS_MAILBOX_SIGNALS as usize {
            return Err(format!(
                "mailbox {mbox_id} signal_count {} exceeded limit",
                slot.signal_count
            ));
        }
        if slot.data_count > slot.capacity {
            return Err(format!(
                "mailbox {mbox_id} overflow: data_count={} > capacity={}",
                slot.data_count, slot.capacity
            ));
        }
        if !slot.send_waiters.is_empty() && slot.data_count < slot.capacity {
            return Err(format!(
                "mailbox {mbox_id} lost wakeup: {} send_waiters parked while data_count={} < capacity={}",
                slot.send_waiters.len(),
                slot.data_count,
                slot.capacity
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
        if let Some(ref waiter) = slot.recv_waiter {
            let ok = matches!(
                owner.state,
                ProcState::Waiting(WaitState::Receive {
                    mailbox_id,
                    timer_id,
                }) if mailbox_id == mbox_id && timer_id == waiter.timer_id
            );
            if !ok || !self.timer_deadlines.contains_key(&waiter.timer_id) {
                return Err(format!(
                    "mailbox {mbox_id} recv_waiter inconsistent with owner p{} state",
                    slot.owner_pid
                ));
            }
        }
        for waiter in &slot.send_waiters {
            let ok = self.procs.get(&waiter.sender_pid).is_some_and(|p| {
                matches!(
                    p.state,
                    ProcState::Waiting(WaitState::SendWait {
                        mailbox_id,
                        waiter_id,
                        timer_id,
                    }) if mailbox_id == mbox_id
                        && waiter_id == waiter.waiter_id
                        && timer_id == waiter.timer_id
                )
            });
            if !ok || !self.timer_deadlines.contains_key(&waiter.timer_id) {
                return Err(format!(
                    "mailbox {mbox_id} send_waiter {} inconsistent with sender p{}",
                    waiter.waiter_id, waiter.sender_pid
                ));
            }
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
        Ok(())
    }

    fn check_proc_invariant(&self, pid: u64, proc: &ProcessVm<'_>) -> Result<(), String> {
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
        for sw in &proc.stop_waiters {
            let ok = self.procs.get(&sw.caller_pid).is_some_and(|caller| {
                matches!(
                    caller.state,
                    ProcState::Waiting(WaitState::Stopping {
                        target_pid,
                        timer_id,
                    }) if target_pid == pid && timer_id == sw.timer_id
                )
            });
            if !ok || !self.timer_deadlines.contains_key(&sw.timer_id) {
                return Err(format!(
                    "stop_waiter on p{pid} inconsistent with caller p{}",
                    sw.caller_pid
                ));
            }
        }
        if let ProcState::Waiting(ref wait) = proc.state {
            match wait {
                WaitState::Receive {
                    mailbox_id,
                    timer_id,
                } => {
                    let ok = self.mailboxes.get(mailbox_id).is_some_and(|m| {
                        m.owner_pid == pid
                            && m.recv_waiter
                                .as_ref()
                                .is_some_and(|w| w.timer_id == *timer_id)
                    });
                    if !ok {
                        return Err(format!(
                            "p{pid} waiting on receive m{mailbox_id} without matching recv_waiter"
                        ));
                    }
                }
                WaitState::SendWait {
                    mailbox_id,
                    waiter_id,
                    timer_id,
                } => {
                    let ok = self.mailboxes.get(mailbox_id).is_some_and(|m| {
                        m.send_waiters.iter().any(|w| {
                            w.sender_pid == pid
                                && w.waiter_id == *waiter_id
                                && w.timer_id == *timer_id
                        })
                    });
                    if !ok {
                        return Err(format!(
                            "p{pid} waiting on send_wait m{mailbox_id} without matching send_waiter"
                        ));
                    }
                }
                WaitState::Sleep { timer_id } | WaitState::HttpBackoff { timer_id } => {
                    if !self.timer_deadlines.contains_key(timer_id) {
                        return Err(format!("p{pid} sleeping on missing timer {timer_id}"));
                    }
                }
                WaitState::Stopping {
                    target_pid,
                    timer_id,
                } => {
                    let ok = self.procs.get(target_pid).is_some_and(|t| {
                        t.stop_waiters
                            .iter()
                            .any(|w| w.caller_pid == pid && w.timer_id == *timer_id)
                    });
                    if !ok {
                        return Err(format!(
                            "p{pid} stopping p{target_pid} without matching stop_waiter"
                        ));
                    }
                }
                WaitState::HostIo { .. } | WaitState::HttpAccept { .. } => {}
                WaitState::HttpFake { timer_id, .. } => {
                    if !self.timer_deadlines.contains_key(timer_id) {
                        return Err(format!(
                            "p{pid} waiting on fake http op with missing timer {timer_id}"
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
    use std::rc::Rc;

    use mo_bytecode::types::TypeTable;
    use mo_bytecode::{
        BYTECODE_FLAGS_NONE, BYTECODE_MAGIC, BYTECODE_MAJOR, BYTECODE_MINOR, BytecodeFile, Header,
    };
    use mo_heap::Heap;
    use mo_host::HostContext;

    use super::*;
    use crate::scheduler::sim::{SimConfig, SimDriver};
    use crate::scheduler::types::{
        MessageEncoding, MonitorEntry, ProcHeap, RecvWaiter, SendWaiter, SignalKind, StopWaiter,
    };
    use crate::{Image, Limits, VmStack};

    fn make_image() -> Image {
        let file = BytecodeFile {
            header: Header {
                magic: BYTECODE_MAGIC,
                major: BYTECODE_MAJOR,
                minor: BYTECODE_MINOR,
                flags: BYTECODE_FLAGS_NONE,
                checksum: 0,
            },
            program_checksum: 0,
            strings: Vec::new(),
            types: TypeTable::from_raw(Vec::new(), Vec::new()),
            constants: Vec::new(),
            globals: Vec::new(),
            init: Vec::new(),
            functions: Vec::new(),
            code_offsets: Vec::new(),
            modules: Vec::new(),
            files: Vec::new(),
            debug: Vec::new(),
            services: Vec::new(),
        };
        let verified = mo_bytecode::verify_file(&file).expect("verify empty file");
        Image::init(verified, Limits::default()).expect("empty image")
    }

    fn make_sched<'a>(
        image: &'a Image,
        heap: &'a Heap,
        host: &'a mut HostContext,
    ) -> Scheduler<'a, 'a, 'a> {
        let mut procs = HashMap::new();
        procs.insert(
            0,
            ProcessVm {
                generation: 1,
                code_swap_pending: false,
                heap: ProcHeap::Borrowed(heap),
                limits: Limits::default(),
                stack: VmStack {
                    frames: Vec::new(),
                    regs: Vec::new(),
                    states: Vec::new(),
                    scratch_args: Vec::new(),
                },
                stack_bytes: 0,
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
        Scheduler {
            engine: crate::Engine::Vm,
            scheduler_id: 1,
            code_server: crate::code_server::CodeServer::single(image),
            old_process_count: 0,
            upgrade_rx: None,
            pending_drain: None,
            host,
            root_limits: Limits::default(),
            root_hash_key: heap.hash_key(),
            work_remaining: None,
            keep_running: None,
            observer: None,
            total_steps: 0,
            driver: SchedulerDriver::Simulated(SimDriver::with_config(SimConfig::basic(1))),
            forced_sim: true,
            trace_scheduling: false,
            bound_caps: Vec::new(),
            procs,
            active_main_pid: 0,
            live_children: 0,
            ready_queue,
            mailboxes: HashMap::new(),
            dropped_mailboxes: Rc::new(std::cell::RefCell::new(Vec::new())),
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
            scheduler_workers: 1,
        }
    }

    #[test]
    fn check_invariants_detects_every_corrupted_scheduler_state() {
        let image = make_image();
        let heap = Heap::new(1024 * 1024);
        let mut host = HostContext::stdio(Vec::new(), Vec::new());

        let mut sched = make_sched(&image, &heap, &mut host);
        assert!(sched.check_invariants().is_ok());

        sched.live_children = 1;
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("live_children mismatch")
        );
        sched.live_children = MO_LIMIT_PROCESS_MAX_CHILDREN as usize + 1;
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("exceeded limit")
        );
        sched.live_children = 0;

        sched.old_process_count = 1;
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("old_process_count mismatch")
        );
        sched.old_process_count = 0;

        sched.timer_deadlines.insert(99, 100);
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("timer table mismatch")
        );
        sched.timer_deadlines.clear();

        let slot = MailboxSlot {
            owner_pid: 0,
            generation: 1,
            msg_ty: 0,
            capacity: 1,
            queue: VecDeque::new(),
            data_count: 1,
            signal_count: 0,
            closed: Rc::new(Cell::new(false)),
            send_waiters: VecDeque::new(),
            recv_waiter: None,
            attached_monitors: BTreeSet::new(),
        };
        sched.mailboxes.insert(1, slot);
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("data_count mismatch")
        );

        sched.mailboxes.get_mut(&1).expect("m1").data_count = 0;
        sched.mailboxes.get_mut(&1).expect("m1").signal_count = 1;
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("signal_count mismatch")
        );

        {
            let m = sched.mailboxes.get_mut(&1).expect("m1");
            m.signal_count = 0;
            m.queue.push_back(MailboxEntry::Data {
                sender: 0,
                bytes: MessageEncoding::SameGen(vec![]),
            });
            m.queue.push_back(MailboxEntry::Data {
                sender: 0,
                bytes: MessageEncoding::SameGen(vec![]),
            });
            m.data_count = 2;
        }
        assert!(sched.check_invariants().unwrap_err().contains("overflow"));

        {
            let m = sched.mailboxes.get_mut(&1).expect("m1");
            m.queue.clear();
            m.data_count = 0;
            m.send_waiters.push_back(SendWaiter {
                waiter_id: 1,
                sender_pid: 0,
                bytes: MessageEncoding::SameGen(vec![]),
                dest_reg: 0,
                result_ty: 0,
                next_pc: 0,
                timer_id: 1,
            });
        }
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("lost wakeup")
        );

        {
            let m = sched.mailboxes.get_mut(&1).expect("m1");
            m.send_waiters.clear();
            m.closed.set(true);
        }
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("marked closed")
        );

        {
            let m = sched.mailboxes.get_mut(&1).expect("m1");
            m.closed.set(false);
            m.owner_pid = 999;
        }
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("owner p999 missing")
        );

        {
            let m = sched.mailboxes.get_mut(&1).expect("m1");
            m.owner_pid = 0;
            m.recv_waiter = Some(RecvWaiter {
                want_signals: false,
                dest_reg: 0,
                result_ty: 0,
                next_pc: 0,
                timer_id: 5,
            });
        }
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("recv_waiter inconsistent")
        );

        {
            let m = sched.mailboxes.get_mut(&1).expect("m1");
            m.recv_waiter = None;
            m.attached_monitors.insert(77);
        }
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("missing/mismatched monitor")
        );
        sched.mailboxes.clear();

        sched.monitors.insert(
            77,
            MonitorEntry {
                watcher_pid: 0,
                dest_mailbox_id: 1,
                target_pid: 0,
            },
        );
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("missing from watcher")
        );
        sched
            .procs
            .get_mut(&0)
            .expect("p0")
            .outgoing_monitors
            .insert(77);
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("missing from target")
        );
        sched
            .procs
            .get_mut(&0)
            .expect("p0")
            .incoming_monitors
            .insert(77);
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("missing from mailbox")
        );
        sched.monitors.clear();
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("stale outgoing monitor")
        );
        sched
            .procs
            .get_mut(&0)
            .expect("p0")
            .outgoing_monitors
            .clear();
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("stale incoming monitor")
        );
        sched
            .procs
            .get_mut(&0)
            .expect("p0")
            .incoming_monitors
            .clear();

        sched.procs.get_mut(&0).expect("p0").links.insert(42);
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("asymmetric link")
        );
        sched.procs.get_mut(&0).expect("p0").links.clear();

        sched
            .procs
            .get_mut(&0)
            .expect("p0")
            .owned_mailboxes
            .push(55);
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("stale owned mailbox")
        );
        sched.procs.get_mut(&0).expect("p0").owned_mailboxes.clear();

        sched
            .procs
            .get_mut(&0)
            .expect("p0")
            .stop_waiters
            .push(StopWaiter {
                caller_pid: 0,
                dest_reg: 0,
                result_ty: 0,
                next_pc: 0,
                timer_id: 9,
            });
        assert!(
            sched
                .check_invariants()
                .unwrap_err()
                .contains("stop_waiter")
        );
        sched.procs.get_mut(&0).expect("p0").stop_waiters.clear();

        for bad_wait in [
            WaitState::Receive {
                mailbox_id: 1,
                timer_id: 1,
            },
            WaitState::SendWait {
                mailbox_id: 1,
                waiter_id: 1,
                timer_id: 1,
            },
            WaitState::Sleep { timer_id: 1 },
            WaitState::Stopping {
                target_pid: 0,
                timer_id: 1,
            },
        ] {
            sched.procs.get_mut(&0).expect("p0").state = ProcState::Waiting(bad_wait);
            assert!(sched.check_invariants().is_err());
        }

        let _ = SignalKind::CodeSwap;
    }
}
