use super::*;

impl WorkerRuntime<'_, '_, '_, '_> {
    pub(super) fn op_http_accept_spawn(&mut self, pid: u64, req: ProcessOpRequest) {
        let timeout_us = req.args[2].as_duration();
        if timeout_us < 0 {
            self.handle_host_error(
                pid,
                HostError::Bug {
                    reason: "negative timeout duration",
                    detail: None,
                },
            );
            return;
        }
        let Some(cap) = self.bind_processes_cap(&req.args[1]) else {
            self.finish_http_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                &HttpServerErr::ConnectionClosed,
            );
            return;
        };
        if is_fake_listener(&req.args[0]) {
            self.finish_http_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                &HttpServerErr::ConnectionClosed,
            );
            return;
        }
        let child_heap_limit = self.hub.root_limits.heap_size;
        let Some(parent_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let parent_file = self.code_server.file_for(parent_gen);
        let seed_res = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            WorkerClosureSeed::snapshot(
                proc.heap.as_heap(),
                parent_file,
                self.host,
                &req.args[3],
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
                self.finish_http_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    &HttpServerErr::ProtocolError(
                        "handler closure cannot cross process boundary".to_string(),
                    ),
                );
                return;
            }
        };

        let at_cap = {
            let st = self
                .hub
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.live_children >= MO_LIMIT_PROCESS_MAX_CHILDREN as usize || !cap.budget.can_reserve()
        };
        if at_cap {
            if timeout_us > 0 {
                let backoff_us = (timeout_us as u64).min(5_000);
                let deadline = self.hub.now_us().saturating_add(backoff_us);
                let timer_id = self.schedule_timer(
                    deadline,
                    LocalTimerEvent::HttpCapacityBackoff {
                        pid,
                        dest_reg: req.dest_reg,
                        result_ty: req.result_ty,
                        next_pc: req.next_pc,
                    },
                );
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::Waiting(LocalWait::HttpBackoff { timer_id });
                }
                return;
            }
            self.finish_http_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                &HttpServerErr::TooManyConnections,
            );
            return;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let Some(work) = prepare_real_accept(
            &req.args[0],
            Duration::from_micros(timeout_us as u64),
            Arc::clone(&cancel),
        ) else {
            self.finish_http_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                &HttpServerErr::ConnectionClosed,
            );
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
            proc.state = LocalProcState::Waiting(LocalWait::HttpAccept {
                io_id,
                cancel,
                budget: Arc::clone(&cap.budget),
                seed: seed_opt,
                child_heap_limit,
                dest_reg: req.dest_reg,
                result_ty: req.result_ty,
                next_pc: req.next_pc,
            });
        }
        self.hub
            .submit_io(self.worker_id, pid, io_id, BlockingIoWork::from_http(work));
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "completing an HTTP accept forwards budget, seed, destination register/type/pc, and IO result"
    )]
    pub(super) fn finish_real_http_accept(
        &mut self,
        pid: u64,
        budget: Arc<ChildBudget>,
        seed_opt: Option<WorkerClosureSeed>,
        child_heap_limit: usize,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        done: BlockingIoDone,
    ) {
        let accepted = match done.into_http_accept() {
            Ok(Ok(acc)) => acc,
            Ok(Err(err)) => {
                self.finish_http_err(pid, dest_reg, result_ty, next_pc, &err);
                return;
            }
            Err(err) => {
                self.handle_host_error(pid, err);
                return;
            }
        };

        let Some(parent_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let remote_seed = match seed_opt {
            None => Ok(None),
            Some(seed) => match seed.try_into_send() {
                Ok(s) => Ok(Some(s)),
                Err(local) => Err(local),
            },
        };
        let can_queue_remote = remote_seed.is_ok() && self.hub.try_reserve_spawn_slot();

        let child_pid = {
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
            if st.live_children >= MO_LIMIT_PROCESS_MAX_CHILDREN as usize || !budget.try_reserve() {
                None
            } else {
                let cpid = st.next_pid;
                st.next_pid += 1;
                st.live_children += 1;
                if parent_gen != st.current_gen.id {
                    st.old_process_count += 1;
                }
                let child_swap_pending = parent_gen != st.current_gen.id;
                st.procs.insert(
                    cpid,
                    ProcMeta {
                        generation: parent_gen,
                        code_swap_pending: child_swap_pending,
                        owner_worker: if can_queue_remote {
                            None
                        } else {
                            Some(self.worker_id)
                        },
                        owned_mailboxes: Vec::new(),
                        trap_exits_mailboxes: Vec::new(),
                        links: BTreeSet::new(),
                        outgoing_monitors: BTreeSet::new(),
                        incoming_monitors: BTreeSet::new(),
                        stop_waiters: Vec::new(),
                        budget: Some(Arc::clone(&budget)),
                        wait: MetaWait::None,
                        pending_events: VecDeque::new(),
                    },
                );
                Some(cpid)
            }
        };
        let Some(child_pid) = child_pid else {
            if can_queue_remote {
                self.hub.release_spawn_slot();
            }
            self.finish_http_err(
                pid,
                dest_reg,
                result_ty,
                next_pc,
                &HttpServerErr::TooManyConnections,
            );
            return;
        };

        let types = &self.file_for_gen(parent_gen).types;
        let ok_pid_ty = types.get(result_ty).cases[0].fields[0].ty;
        let parent_res = {
            let Some(proc) = self.procs.get(&pid) else {
                if can_queue_remote {
                    self.hub.release_spawn_slot();
                }
                self.rollback_unstarted_http_child(child_pid, &budget);
                return;
            };
            let heap = proc.heap.as_heap();
            heap.alloc_capability(Capability::ProcessId, ok_pid_ty, Rc::new(child_pid))
                .and_then(|v| heap.make_result(types, result_ty, Ok(v)))
        };
        let parent_val = match parent_res {
            Ok(v) => v,
            Err(_) => {
                if can_queue_remote {
                    self.hub.release_spawn_slot();
                }
                self.rollback_unstarted_http_child(child_pid, &budget);
                self.handle_oom(pid);
                return;
            }
        };
        self.finish_op_ok(pid, dest_reg, next_pc, parent_val);

        if can_queue_remote {
            let send_seed = match remote_seed {
                Ok(s) => s,
                Err(_) => unreachable!("can_queue_remote implies remote_seed is Ok"),
            };
            self.hub.push_spawn_job_reserved(SpawnJob {
                pid: child_pid,
                generation: parent_gen,
                child_heap_limit,
                kind: SpawnKind::HttpExchange {
                    accepted,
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
        let init = match remote_seed {
            Ok(None) => Err(ExitReason::OutOfMemory),
            Ok(Some(seed)) => self.init_send_http_child_stack(
                parent_gen,
                seed,
                &child_heap,
                child_limits,
                accepted,
            ),
            Err(local_seed) => self.init_local_http_child_stack(
                parent_gen,
                local_seed,
                &child_heap,
                child_limits,
                accepted,
            ),
        };
        match init {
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
            Err(reason) => self.terminate_in_hub(child_pid, reason),
        }
    }
}
