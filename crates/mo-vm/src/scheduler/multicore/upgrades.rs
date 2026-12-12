use super::*;

impl WorkerRuntime<'_, '_, '_, '_> {
    pub(super) fn poll_upgrade_commands(&mut self) {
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
                    code,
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
                    let image = match code.init(self.hub.root_limits, self.hub.engine) {
                        Ok(image) => image,
                        Err(error) => {
                            let _ = reply.send(Err(error));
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
                    self.code_server.reclaim_old();
                    self.code_server.promote(new_gen);

                    let mut wakes = Vec::new();
                    let mut reclaim_self = false;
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
                            reclaim_self = true;
                            for wid in 1..self.hub.worker_count {
                                wakes.push((wid, WorkerEvent::ReclaimOld));
                            }
                        }
                    }
                    if reclaim_self {
                        self.code_server.reclaim_old();
                    }
                    self.deliver_split_wakes(wakes);
                    let spawn_res = self.spawn_upgraded_main().map(|()| new_gen_id);
                    let _ = reply.send(spawn_res);
                }
            }
        }
    }

    pub(super) fn check_pending_drain(&mut self) {
        let mut wakes = Vec::new();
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
                    let active_main = st.active_main_pid;
                    for pid in pinned {
                        if pid != active_main && st.procs.contains_key(&pid) {
                            st.terminate_process(
                                &mut wakes,
                                pid,
                                ExitReason::CodePurged,
                                self.hub.worker_count,
                            );
                        }
                    }
                    purge_reply = Some((drain.reply, count));
                }
            }
        }
        self.deliver_split_wakes(wakes);
        if let Some((reply, count)) = purge_reply {
            let _ = reply.send(Ok(DrainOutcome::Purged { count }));
        }
    }

    fn spawn_upgraded_main(&mut self) -> Result<(), String> {
        self.sync_code_server();
        let cur_id = self.code_server.current_id();
        let cur = self.code_server.current();
        let Some(main_fn) = cur.main_fn else {
            return Err("new code generation has no main entry".to_string());
        };
        let new_heap =
            Heap::new_with_hash_key(self.hub.root_limits.heap_size, self.hub.root_hash_key);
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
                let new_pid = {
                    let mut st = self
                        .hub
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let pid = st.next_pid;
                    st.next_pid += 1;
                    st.procs.insert(
                        pid,
                        ProcMeta {
                            generation: cur_id,
                            code_swap_pending: false,
                            owner_worker: Some(0),
                            wait: MetaWait::None,
                            owned_mailboxes: Vec::new(),
                            trap_exits_mailboxes: Vec::new(),
                            links: BTreeSet::new(),
                            outgoing_monitors: BTreeSet::new(),
                            incoming_monitors: BTreeSet::new(),
                            stop_waiters: Vec::new(),
                            budget: None,
                            pending_events: VecDeque::new(),
                        },
                    );
                    st.active_main_pid = pid;
                    pid
                };
                self.procs.insert(
                    new_pid,
                    LocalProc {
                        generation: cur_id,
                        heap: ProcHeap::Owned(new_heap),
                        limits: self.hub.root_limits,
                        stack,
                        stack_bytes,
                        state: LocalProcState::Runnable,
                    },
                );
                self.active_main_pid = new_pid;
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
                self.ready.push_back(new_pid);
                Ok(())
            }
            Err(defect) => {
                let msg = defect.reason.clone();
                self.root_outcome = Some(ControlledOutcome::Stopped(*defect));
                Err(msg)
            }
        }
    }

    pub(super) fn op_code_upgraded(&mut self, pid: u64, req: ProcessOpRequest) {
        let upgraded = if self.bind_processes_cap(&req.args[0]).is_some() {
            let st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.procs
                .get(&pid)
                .is_some_and(|m| m.generation != st.current_gen.id)
        } else {
            false
        };
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Bool(upgraded));
    }

    pub(super) fn op_process_swap(&mut self, pid: u64, req: ProcessOpRequest) {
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

        let new_stack = VmStack::with_initial_frame(
            cur_file,
            new_fn_idx,
            vec![new_inbox, new_state],
            stack_bytes,
        );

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
}
