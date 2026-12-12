use super::*;

impl WorkerRuntime<'_, '_, '_, '_> {
    pub(super) fn schedule_timer(&mut self, deadline_us: u64, event: LocalTimerEvent) -> u64 {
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

    pub(super) fn drain_dropped_mailboxes(&mut self) {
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

    pub(super) fn drain_inbox_events(&mut self) {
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

    pub(super) fn apply_worker_event(&mut self, ev: WorkerEvent) {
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
                    let defect =
                        self.build_proc_defect(self.active_main_pid, reason, None, 0, None);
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

    pub(super) fn cancel_local_wait(&mut self, state: &mut LocalProcState) {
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

    pub(super) fn fire_due_timers(&mut self) {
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
}
