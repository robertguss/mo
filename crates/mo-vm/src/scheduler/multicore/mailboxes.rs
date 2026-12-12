use super::*;

impl WorkerRuntime<'_, '_, '_, '_> {
    pub(super) fn op_open_mailbox(&mut self, pid: u64, req: ProcessOpRequest) {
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

    pub(super) fn op_pid_send(&mut self, pid: u64, req: ProcessOpRequest) {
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

    pub(super) fn op_pid_send_wait(&mut self, pid: u64, req: ProcessOpRequest) {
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

    pub(super) fn op_mailbox_receive(
        &mut self,
        pid: u64,
        req: ProcessOpRequest,
        want_signals: bool,
    ) {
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

    pub(super) fn complete_pending_receive(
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

    pub(super) fn op_mailbox_trap_exits(&mut self, pid: u64, req: ProcessOpRequest) {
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

    pub(super) fn op_mailbox_len(&mut self, pid: u64, req: ProcessOpRequest) {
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

    pub(super) fn op_mailbox_close(&mut self, pid: u64, req: ProcessOpRequest) {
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
}
