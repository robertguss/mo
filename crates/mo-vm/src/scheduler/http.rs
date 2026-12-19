use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use mo_bytecode::Capability;
use mo_def::HostOpId;
use mo_def::limits::MO_LIMIT_PROCESS_MAX_CHILDREN;
use mo_heap::{BudgetLease, Heap, Value};
use mo_host::http_server::{
    AcceptedExchange, FakePoll, HttpServerErr, is_fake_listener, make_http_err,
    poll_fake_body_reader, poll_fake_open, poll_fake_ws, poll_fake_ws_receive, prepare_real_accept,
    start_fake_open, start_fake_ws, try_fake_accept,
};
use mo_host::{BlockingIoDone, BlockingIoWork, HostError};

use crate::Limits;
use crate::spawn_seed::{SpawnSeedError, WorkerClosureSeed};

use super::WorkerRuntime;
use super::types::{
    ChildArg, ChildBudget, ChildSeed, ExitReason, FakeHttpOp, LocalProc, LocalProcState, LocalWait,
    ProcHeap, ProcMeta, ProcessOpRequest, SpawnJob, SpawnKind, TimerEvent,
};

impl WorkerRuntime<'_, '_, '_> {
    pub(super) fn handle_http_scheduler_op(&mut self, pid: u64, req: ProcessOpRequest) {
        match req.op {
            HostOpId::HttpListenerAcceptSpawn => self.op_http_accept_spawn(pid, req),
            HostOpId::HttpServerFakeOpen => self.op_http_fake_open(pid, req),
            HostOpId::HttpServerFakeWs => self.op_http_fake_ws(pid, req),
            HostOpId::HttpBodyReaderNext => self.op_http_fake_body_next(pid, req),
            HostOpId::HttpWsReceive => self.op_http_fake_ws_recv(pid, req),
            _ => unreachable!("unexpected op in handle_http_scheduler_op"),
        }
    }

    pub(super) fn finish_http_err_recorded(
        &mut self,
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        err: &HttpServerErr,
        trace_args: Option<(&[u32], &[Value])>,
    ) {
        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let types = &self.file_for_gen(proc_gen).types;
        let val = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            make_http_err(proc.heap.as_heap(), types, result_ty, err)
        };
        if let Some((arg_types, recorded_args)) = trace_args
            && let Some(recorder) = self.host.trace_recorder()
        {
            let rec_res = val.as_ref().cloned().map_err(|e| match e {
                HostError::Bug { reason, detail } => HostError::Bug {
                    reason,
                    detail: detail.clone(),
                },
                HostError::OutOfMemory { value_bytes_limit } => HostError::OutOfMemory {
                    value_bytes_limit: *value_bytes_limit,
                },
                HostError::UnimplementedCapability(c) => HostError::UnimplementedCapability(*c),
                HostError::Internal { reason } => HostError::Internal { reason },
            });
            recorder.record_host_op(
                &self.file_for_gen(proc_gen).types,
                HostOpId::HttpListenerAcceptSpawn,
                result_ty,
                arg_types,
                recorded_args,
                &rec_res,
            );
        }
        match val {
            Ok(v) => self.finish_op_ok(pid, dest_reg, next_pc, v),
            Err(e) => self.handle_host_error(pid, e),
        }
    }

    pub(super) fn finish_http_err(
        &mut self,
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        err: &HttpServerErr,
    ) {
        self.finish_http_err_recorded(pid, dest_reg, result_ty, next_pc, err, None);
    }

    fn op_http_accept_spawn(&mut self, pid: u64, req: ProcessOpRequest) {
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
        let is_fake = is_fake_listener(&req.args[0]);
        if is_fake && (self.worker_id != 0 || self.driver.active_workers() > 1) {
            self.finish_http_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                &HttpServerErr::ConnectionClosed,
            );
            return;
        }
        let child_heap_limit = self.root_limits.heap_size;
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

        if !is_fake && let Some(player) = self.host.trace_player() {
            let replayed = {
                let Some(proc) = self.procs.get(&pid) else {
                    return;
                };
                player.replay_host_call(
                    proc.heap.as_heap(),
                    &self.file_for_gen(parent_gen).types,
                    HostOpId::HttpListenerAcceptSpawn,
                    req.result_ty,
                )
            };
            match replayed {
                Ok(val) => {
                    if val.as_tag() == 0 {
                        self.spawn_http_exchange_child(
                            pid,
                            Arc::clone(&cap.budget),
                            seed_opt,
                            child_heap_limit,
                            AcceptedExchange::replay(),
                            req.dest_reg,
                            req.result_ty,
                            req.next_pc,
                            None,
                        );
                    } else {
                        self.finish_op_ok(pid, req.dest_reg, req.next_pc, val);
                    }
                }
                Err(err) => self.handle_host_error(pid, err),
            }
            return;
        }

        if !is_fake && cap.simulated_seed.is_none() {
            self.maybe_start_workers();
        }

        let rec_arg_types: Vec<u32> = req.arg_types.iter().take(3).copied().collect();
        let rec_args: Vec<Value> = req.args.iter().take(3).cloned().collect();

        let at_cap = self.driver.read_coord(|st| {
            st.live_children >= MO_LIMIT_PROCESS_MAX_CHILDREN as usize || !cap.budget.can_reserve()
        });
        if at_cap {
            if !is_fake && !self.driver.is_simulated() && timeout_us > 0 {
                let backoff_us = (timeout_us as u64).min(5_000);
                let deadline = self.driver.now_us().saturating_add(backoff_us);
                let timer_id = self.schedule_timer(
                    deadline,
                    TimerEvent::HttpCapacityBackoff {
                        pid,
                        dest_reg: req.dest_reg,
                        result_ty: req.result_ty,
                        next_pc: req.next_pc,
                        arg_types: rec_arg_types,
                        recorded_args: rec_args,
                    },
                );
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::Waiting(LocalWait::HttpBackoff { timer_id });
                }
                return;
            }
            let trace_pair = (!is_fake).then_some((rec_arg_types.as_slice(), rec_args.as_slice()));
            self.finish_http_err_recorded(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                &HttpServerErr::TooManyConnections,
                trace_pair,
            );
            return;
        }

        if is_fake {
            match try_fake_accept(&req.args[0]) {
                FakePoll::Ready(Ok(accepted)) => {
                    self.spawn_http_exchange_child(
                        pid,
                        Arc::clone(&cap.budget),
                        seed_opt,
                        child_heap_limit,
                        accepted,
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                        None,
                    );
                }
                FakePoll::Ready(Err(err)) => {
                    self.finish_http_err(pid, req.dest_reg, req.result_ty, req.next_pc, &err);
                }
                FakePoll::Pending => {
                    if timeout_us == 0 {
                        self.finish_http_err(
                            pid,
                            req.dest_reg,
                            req.result_ty,
                            req.next_pc,
                            &HttpServerErr::TimedOut,
                        );
                        return;
                    }
                    self.park_fake_http_waiter(
                        pid,
                        timeout_us as u64,
                        FakeHttpOp::AcceptSpawn {
                            listener: req.args[0].clone(),
                            budget: Arc::clone(&cap.budget),
                            seed: seed_opt,
                            child_heap_limit,
                            result_ty: req.result_ty,
                        },
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                    );
                }
            }
            return;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let upgrade_wake = Arc::new(AtomicBool::new(false));
        let Some(work) = prepare_real_accept(
            &req.args[0],
            Duration::from_micros(timeout_us as u64),
            Arc::clone(&cancel),
            Arc::clone(&upgrade_wake),
        ) else {
            self.finish_http_err_recorded(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                &HttpServerErr::ConnectionClosed,
                Some((&rec_arg_types, &rec_args)),
            );
            return;
        };
        let io_id = self.driver.next_io_id();
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.state = LocalProcState::Waiting(LocalWait::HttpAccept {
                io_id,
                cancel,
                upgrade_wake,
                budget: Arc::clone(&cap.budget),
                seed: seed_opt,
                child_heap_limit,
                dest_reg: req.dest_reg,
                result_ty: req.result_ty,
                next_pc: req.next_pc,
                arg_types: rec_arg_types,
                recorded_args: rec_args,
            });
        }
        self.submit_io(pid, io_id, BlockingIoWork::from_http(work));
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "spawning an HTTP exchange child threads parent op target, budget, seed, and accepted connection"
    )]
    pub(super) fn spawn_http_exchange_child(
        &mut self,
        pid: u64,
        budget: Arc<ChildBudget>,
        seed_opt: Option<WorkerClosureSeed>,
        child_heap_limit: usize,
        accepted: AcceptedExchange,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        trace_args: Option<(&[u32], &[Value])>,
    ) {
        let Some(parent_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let remote_seed = match seed_opt {
            None => Ok(None),
            Some(seed) => {
                if self.driver.active_workers() > 1 {
                    match seed.try_into_send() {
                        Ok(s) => Ok(Some(s)),
                        Err(local) => Err(local),
                    }
                } else {
                    Err(seed)
                }
            }
        };
        let can_queue_remote = remote_seed.is_ok() && self.try_reserve_spawn_slot();

        let child_pid = self.driver.with_coord(|st, sim| {
            if !st.procs.contains_key(&pid) {
                return Err(None);
            }
            if st.live_children >= MO_LIMIT_PROCESS_MAX_CHILDREN as usize || !budget.try_reserve() {
                return Err(Some(()));
            }
            let cpid = st.next_pid;
            st.next_pid += 1;
            st.live_children += 1;
            if parent_gen != st.current_gen_id {
                st.old_process_count += 1;
            }
            st.procs.insert(
                cpid,
                ProcMeta::new(
                    parent_gen,
                    if can_queue_remote {
                        None
                    } else {
                        Some(self.worker_id)
                    },
                    Vec::new(),
                    BTreeSet::new(),
                    Some(Arc::clone(&budget)),
                ),
            );
            if let Some(sim) = sim {
                sim.log(format!("http_accept_spawn p{cpid} from=p{pid}"));
            }
            Ok(cpid)
        });
        let child_pid = match child_pid {
            Ok(cpid) => cpid,
            Err(None) => {
                if can_queue_remote {
                    self.release_spawn_slot();
                }
                return;
            }
            Err(Some(())) => {
                if can_queue_remote {
                    self.release_spawn_slot();
                }
                self.finish_http_err_recorded(
                    pid,
                    dest_reg,
                    result_ty,
                    next_pc,
                    &HttpServerErr::TooManyConnections,
                    trace_args,
                );
                return;
            }
        };

        let types = &self.file_for_gen(parent_gen).types;
        let ok_pid_ty = types.get(result_ty).cases[0].fields[0].ty;
        let parent_result = {
            let Some(proc) = self.procs.get(&pid) else {
                if can_queue_remote {
                    self.release_spawn_slot();
                }
                self.rollback_unstarted_child(pid, child_pid, None, &budget);
                return;
            };
            let heap = proc.heap.as_heap();
            heap.alloc_capability(Capability::ProcessId, ok_pid_ty, Rc::new(child_pid))
                .and_then(|v| heap.make_result(types, result_ty, Ok(v)))
        };
        let parent_val = match parent_result {
            Ok(v) => v,
            Err(_) => {
                if can_queue_remote {
                    self.release_spawn_slot();
                }
                self.rollback_unstarted_child(pid, child_pid, None, &budget);
                self.handle_oom(pid);
                return;
            }
        };
        if let Some((arg_types, recorded_args)) = trace_args
            && let Some(recorder) = self.host.trace_recorder()
        {
            recorder.record_host_op(
                &self.file_for_gen(parent_gen).types,
                HostOpId::HttpListenerAcceptSpawn,
                result_ty,
                arg_types,
                recorded_args,
                &Ok(parent_val.clone()),
            );
        }

        self.trace_scheduling = true;

        if can_queue_remote {
            let send_seed = match remote_seed {
                Ok(s) => s,
                Err(_) => unreachable!("can_queue_remote implies remote_seed is Ok"),
            };
            let (seed, seed_lease) = match send_seed {
                Some(s) if s.estimated_bytes > 0 => {
                    match BudgetLease::acquire(&self.root_budget, s.estimated_bytes) {
                        Ok(lease) => (Some(s), Some(lease)),
                        Err(_) => (None, None),
                    }
                }
                other => (other, None),
            };
            self.finish_op_ok(pid, dest_reg, next_pc, parent_val);
            self.push_spawn_job_reserved(SpawnJob {
                pid: child_pid,
                generation: parent_gen,
                child_heap_limit,
                seed_lease,
                kind: SpawnKind::HttpExchange { accepted, seed },
            });
            return;
        }

        let child_limits = Limits {
            stack_size: self.root_limits.stack_size,
            call_depth: self.root_limits.call_depth,
            heap_size: child_heap_limit,
        };
        let child_heap = Heap::with_budget_and_hash_key(
            self.root_budget.child(child_heap_limit),
            self.root_hash_key,
        );
        let child_seed = match remote_seed {
            Ok(None) => None,
            Ok(Some(s)) => Some(ChildSeed::Send(s)),
            Err(local) => Some(ChildSeed::Local(local)),
        };
        let child_init = match child_seed {
            None => Err(ExitReason::OutOfMemory),
            Some(seed) => self.init_child_stack(
                parent_gen,
                seed,
                &child_heap,
                child_limits,
                ChildArg::HttpExchange(accepted),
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
                self.finish_op_ok(pid, dest_reg, next_pc, parent_val);
            }
            Err(reason) => {
                self.finish_op_ok(pid, dest_reg, next_pc, parent_val);
                self.terminate_process(child_pid, reason);
            }
        }
    }

    fn require_single_worker_for_fake_http(&mut self, pid: u64) -> bool {
        if self.worker_id != 0 || self.driver.active_workers() > 1 {
            self.fail_bug(pid, "fake HTTP operations require single-worker execution");
            return false;
        }
        true
    }

    fn op_http_fake_open(&mut self, pid: u64, req: ProcessOpRequest) {
        if !self.require_single_worker_for_fake_http(pid) {
            return;
        }
        let timeout_us = req.args[7].as_duration();
        if timeout_us < 0 {
            self.finish_http_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                &HttpServerErr::ProtocolError("negative timeout duration".to_string()),
            );
            return;
        }
        let waiter = match start_fake_open(&req.args, false) {
            Ok(Ok(w)) => w,
            Ok(Err(err)) => {
                self.finish_http_err(pid, req.dest_reg, req.result_ty, req.next_pc, &err);
                return;
            }
            Err(e) => {
                self.handle_host_error(pid, e);
                return;
            }
        };
        let poll = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let types = &self.file_for_gen(proc.generation).types;
            poll_fake_open(&waiter, proc.heap.as_heap(), types, req.result_ty)
        };
        match poll {
            FakePoll::Ready(Ok(val)) => self.finish_op_ok(pid, req.dest_reg, req.next_pc, val),
            FakePoll::Ready(Err(e)) => self.handle_host_error(pid, e),
            FakePoll::Pending => {
                if timeout_us == 0 {
                    self.finish_http_err(
                        pid,
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                        &HttpServerErr::TimedOut,
                    );
                } else {
                    self.park_fake_http_waiter(
                        pid,
                        timeout_us as u64,
                        FakeHttpOp::FakeOpen {
                            waiter,
                            result_ty: req.result_ty,
                        },
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                    );
                }
            }
        }
        self.poll_fake_http_waiters();
    }

    fn op_http_fake_ws(&mut self, pid: u64, req: ProcessOpRequest) {
        if !self.require_single_worker_for_fake_http(pid) {
            return;
        }
        let timeout_us = req.args[7].as_duration();
        if timeout_us < 0 {
            self.finish_http_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                &HttpServerErr::ProtocolError("negative timeout duration".to_string()),
            );
            return;
        }
        let waiter = match start_fake_ws(&req.args) {
            Ok(Ok(w)) => w,
            Ok(Err(err)) => {
                self.finish_http_err(pid, req.dest_reg, req.result_ty, req.next_pc, &err);
                return;
            }
            Err(e) => {
                self.handle_host_error(pid, e);
                return;
            }
        };
        let poll = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let types = &self.file_for_gen(proc.generation).types;
            poll_fake_ws(&waiter, proc.heap.as_heap(), types, req.result_ty)
        };
        match poll {
            FakePoll::Ready(Ok(val)) => self.finish_op_ok(pid, req.dest_reg, req.next_pc, val),
            FakePoll::Ready(Err(e)) => self.handle_host_error(pid, e),
            FakePoll::Pending => {
                if timeout_us == 0 {
                    self.finish_http_err(
                        pid,
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                        &HttpServerErr::TimedOut,
                    );
                } else {
                    self.park_fake_http_waiter(
                        pid,
                        timeout_us as u64,
                        FakeHttpOp::FakeWs {
                            waiter,
                            result_ty: req.result_ty,
                        },
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                    );
                }
            }
        }
        self.poll_fake_http_waiters();
    }

    fn op_http_fake_body_next(&mut self, pid: u64, req: ProcessOpRequest) {
        if !self.require_single_worker_for_fake_http(pid) {
            return;
        }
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
        let max_bytes = usize::try_from(req.args[1].as_int().max(1)).unwrap_or(65536);
        let poll = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let types = &self.file_for_gen(proc.generation).types;
            poll_fake_body_reader(
                &req.args[0],
                max_bytes,
                proc.heap.as_heap(),
                types,
                req.result_ty,
            )
        };
        match poll {
            FakePoll::Ready(Ok(val)) => self.finish_op_ok(pid, req.dest_reg, req.next_pc, val),
            FakePoll::Ready(Err(e)) => self.handle_host_error(pid, e),
            FakePoll::Pending => {
                if timeout_us == 0 {
                    self.finish_http_err(
                        pid,
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                        &HttpServerErr::TimedOut,
                    );
                } else {
                    self.park_fake_http_waiter(
                        pid,
                        timeout_us as u64,
                        FakeHttpOp::BodyReaderNext {
                            reader: req.args[0].clone(),
                            max_bytes,
                            result_ty: req.result_ty,
                        },
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                    );
                }
            }
        }
        self.poll_fake_http_waiters();
    }

    fn op_http_fake_ws_recv(&mut self, pid: u64, req: ProcessOpRequest) {
        if !self.require_single_worker_for_fake_http(pid) {
            return;
        }
        let timeout_us = req.args[1].as_duration();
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
        let poll = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let types = &self.file_for_gen(proc.generation).types;
            poll_fake_ws_receive(&req.args[0], proc.heap.as_heap(), types, req.result_ty)
        };
        match poll {
            FakePoll::Ready(Ok(val)) => self.finish_op_ok(pid, req.dest_reg, req.next_pc, val),
            FakePoll::Ready(Err(e)) => self.handle_host_error(pid, e),
            FakePoll::Pending => {
                if timeout_us == 0 {
                    self.finish_http_err(
                        pid,
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                        &HttpServerErr::TimedOut,
                    );
                } else {
                    self.park_fake_http_waiter(
                        pid,
                        timeout_us as u64,
                        FakeHttpOp::WsReceive {
                            ws: req.args[0].clone(),
                            result_ty: req.result_ty,
                        },
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                    );
                }
            }
        }
        self.poll_fake_http_waiters();
    }

    fn park_fake_http_waiter(
        &mut self,
        pid: u64,
        timeout_us: u64,
        op: FakeHttpOp,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
    ) {
        let waiter_id = self.driver.with_coord(|st, _| {
            let id = st.next_waiter_id;
            st.next_waiter_id += 1;
            id
        });
        let deadline = self.driver.now_us().saturating_add(timeout_us);
        let timer_id = self.schedule_timer(
            deadline,
            TimerEvent::HttpWaitTimeout {
                pid,
                waiter_id,
                dest_reg,
                result_ty,
                next_pc,
            },
        );
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.state = LocalProcState::Waiting(LocalWait::HttpFake {
                waiter_id,
                timer_id,
                op: Box::new(op),
                dest_reg,
                next_pc,
            });
        }
        if !self.fake_http_waiters.contains(&pid) {
            self.fake_http_waiters.push(pid);
        }
    }

    pub(super) fn poll_fake_http_waiters(&mut self) {
        if self.fake_http_waiters.is_empty() {
            return;
        }
        let mut remaining = Vec::with_capacity(self.fake_http_waiters.len());
        let candidates = std::mem::take(&mut self.fake_http_waiters);
        for pid in candidates {
            let is_waiting = self.procs.get(&pid).is_some_and(|p| {
                matches!(p.state, LocalProcState::Waiting(LocalWait::HttpFake { .. }))
            });
            if !is_waiting {
                continue;
            }
            let Some(proc) = self.procs.get_mut(&pid) else {
                continue;
            };
            let prev = std::mem::replace(&mut proc.state, LocalProcState::Runnable);
            let LocalProcState::Waiting(LocalWait::HttpFake {
                waiter_id,
                timer_id,
                op,
                dest_reg,
                next_pc,
            }) = prev
            else {
                proc.state = prev;
                continue;
            };
            match *op {
                FakeHttpOp::AcceptSpawn {
                    listener,
                    budget,
                    seed,
                    child_heap_limit,
                    result_ty,
                } => match try_fake_accept(&listener) {
                    FakePoll::Pending => {
                        if let Some(p) = self.procs.get_mut(&pid) {
                            p.state = LocalProcState::Waiting(LocalWait::HttpFake {
                                waiter_id,
                                timer_id,
                                op: Box::new(FakeHttpOp::AcceptSpawn {
                                    listener,
                                    budget,
                                    seed,
                                    child_heap_limit,
                                    result_ty,
                                }),
                                dest_reg,
                                next_pc,
                            });
                        }
                        remaining.push(pid);
                    }
                    FakePoll::Ready(Ok(accepted)) => {
                        self.cancel_timer(timer_id);
                        self.spawn_http_exchange_child(
                            pid,
                            budget,
                            seed,
                            child_heap_limit,
                            accepted,
                            dest_reg,
                            result_ty,
                            next_pc,
                            None,
                        );
                    }
                    FakePoll::Ready(Err(err)) => {
                        self.cancel_timer(timer_id);
                        self.finish_http_err(pid, dest_reg, result_ty, next_pc, &err);
                    }
                },
                FakeHttpOp::FakeOpen { waiter, result_ty } => {
                    let poll = {
                        let Some(p) = self.procs.get(&pid) else {
                            continue;
                        };
                        let types = &self.file_for_gen(p.generation).types;
                        poll_fake_open(&waiter, p.heap.as_heap(), types, result_ty)
                    };
                    match poll {
                        FakePoll::Pending => {
                            if let Some(p) = self.procs.get_mut(&pid) {
                                p.state = LocalProcState::Waiting(LocalWait::HttpFake {
                                    waiter_id,
                                    timer_id,
                                    op: Box::new(FakeHttpOp::FakeOpen { waiter, result_ty }),
                                    dest_reg,
                                    next_pc,
                                });
                            }
                            remaining.push(pid);
                        }
                        FakePoll::Ready(Ok(val)) => {
                            self.cancel_timer(timer_id);
                            self.finish_op_ok(pid, dest_reg, next_pc, val);
                        }
                        FakePoll::Ready(Err(err)) => {
                            self.cancel_timer(timer_id);
                            self.handle_host_error(pid, err);
                        }
                    }
                }
                FakeHttpOp::FakeWs { waiter, result_ty } => {
                    let poll = {
                        let Some(p) = self.procs.get(&pid) else {
                            continue;
                        };
                        let types = &self.file_for_gen(p.generation).types;
                        poll_fake_ws(&waiter, p.heap.as_heap(), types, result_ty)
                    };
                    match poll {
                        FakePoll::Pending => {
                            if let Some(p) = self.procs.get_mut(&pid) {
                                p.state = LocalProcState::Waiting(LocalWait::HttpFake {
                                    waiter_id,
                                    timer_id,
                                    op: Box::new(FakeHttpOp::FakeWs { waiter, result_ty }),
                                    dest_reg,
                                    next_pc,
                                });
                            }
                            remaining.push(pid);
                        }
                        FakePoll::Ready(Ok(val)) => {
                            self.cancel_timer(timer_id);
                            self.finish_op_ok(pid, dest_reg, next_pc, val);
                        }
                        FakePoll::Ready(Err(err)) => {
                            self.cancel_timer(timer_id);
                            self.handle_host_error(pid, err);
                        }
                    }
                }
                FakeHttpOp::BodyReaderNext {
                    reader,
                    max_bytes,
                    result_ty,
                } => {
                    let poll = {
                        let Some(p) = self.procs.get(&pid) else {
                            continue;
                        };
                        let types = &self.file_for_gen(p.generation).types;
                        poll_fake_body_reader(
                            &reader,
                            max_bytes,
                            p.heap.as_heap(),
                            types,
                            result_ty,
                        )
                    };
                    match poll {
                        FakePoll::Pending => {
                            if let Some(p) = self.procs.get_mut(&pid) {
                                p.state = LocalProcState::Waiting(LocalWait::HttpFake {
                                    waiter_id,
                                    timer_id,
                                    op: Box::new(FakeHttpOp::BodyReaderNext {
                                        reader,
                                        max_bytes,
                                        result_ty,
                                    }),
                                    dest_reg,
                                    next_pc,
                                });
                            }
                            remaining.push(pid);
                        }
                        FakePoll::Ready(Ok(val)) => {
                            self.cancel_timer(timer_id);
                            self.finish_op_ok(pid, dest_reg, next_pc, val);
                        }
                        FakePoll::Ready(Err(err)) => {
                            self.cancel_timer(timer_id);
                            self.handle_host_error(pid, err);
                        }
                    }
                }
                FakeHttpOp::WsReceive { ws, result_ty } => {
                    let poll = {
                        let Some(p) = self.procs.get(&pid) else {
                            continue;
                        };
                        let types = &self.file_for_gen(p.generation).types;
                        poll_fake_ws_receive(&ws, p.heap.as_heap(), types, result_ty)
                    };
                    match poll {
                        FakePoll::Pending => {
                            if let Some(p) = self.procs.get_mut(&pid) {
                                p.state = LocalProcState::Waiting(LocalWait::HttpFake {
                                    waiter_id,
                                    timer_id,
                                    op: Box::new(FakeHttpOp::WsReceive { ws, result_ty }),
                                    dest_reg,
                                    next_pc,
                                });
                            }
                            remaining.push(pid);
                        }
                        FakePoll::Ready(Ok(val)) => {
                            self.cancel_timer(timer_id);
                            self.finish_op_ok(pid, dest_reg, next_pc, val);
                        }
                        FakePoll::Ready(Err(err)) => {
                            self.cancel_timer(timer_id);
                            self.handle_host_error(pid, err);
                        }
                    }
                }
            }
        }
        self.fake_http_waiters.extend(remaining);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "completing an async HTTP accept forwards the saved accept state and blocking IO result"
    )]
    pub(super) fn finish_real_http_accept(
        &mut self,
        pid: u64,
        budget: Arc<ChildBudget>,
        seed: Option<WorkerClosureSeed>,
        child_heap_limit: usize,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        arg_types: &[u32],
        recorded_args: &[Value],
        done: BlockingIoDone,
    ) {
        match done.into_http_accept() {
            Ok(Ok(accepted)) => {
                self.spawn_http_exchange_child(
                    pid,
                    budget,
                    seed,
                    child_heap_limit,
                    accepted,
                    dest_reg,
                    result_ty,
                    next_pc,
                    Some((arg_types, recorded_args)),
                );
            }
            Ok(Err(err)) => {
                self.finish_http_err_recorded(
                    pid,
                    dest_reg,
                    result_ty,
                    next_pc,
                    &err,
                    Some((arg_types, recorded_args)),
                );
            }
            Err(err) => self.handle_host_error(pid, err),
        }
    }
}
