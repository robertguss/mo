use super::*;

impl WorkerRuntime<'_, '_, '_, '_> {
    pub(super) fn claim_and_materialize(&mut self, job: SpawnJob) {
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
        let closure_val =
            seed.restore(child_heap, &file.types, self.host)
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
        let closure_val =
            seed.restore(child_heap, &file.types, self.host)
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

    pub(super) fn init_send_http_child_stack(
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
        let closure_val =
            seed.restore(child_heap, &file.types, self.host)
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

    pub(super) fn init_local_http_child_stack(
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
        let closure_val =
            seed.restore(child_heap, &file.types, self.host)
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

    pub(super) fn op_spawn(&mut self, pid: u64, req: ProcessOpRequest, linked: bool) {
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
}
