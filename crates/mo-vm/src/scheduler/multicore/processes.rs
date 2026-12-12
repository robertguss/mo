use super::*;

impl WorkerRuntime<'_, '_, '_, '_> {
    pub(super) fn handle_process_op(&mut self, pid: u64, req: ProcessOpRequest) {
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
        let active_main = self
            .hub
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active_main_pid;
        if target_pid == active_main {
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
}
