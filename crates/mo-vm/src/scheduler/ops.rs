use std::collections::{BTreeSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use mo_bytecode::Capability;
use mo_def::HostOpId;
use mo_def::limits::{
    MO_LIMIT_PROCESS_MAX_CHILDREN, MO_LIMIT_PROCESS_MAX_LINKS, MO_LIMIT_PROCESS_MAX_MAILBOX,
    MO_LIMIT_PROCESS_MAX_MAILBOXES, MO_LIMIT_PROCESS_MAX_MONITORS, MO_LIMIT_PROCESS_MAX_MSG_BYTES,
};
use mo_heap::saved::{SavedError, encode_message_charged, encode_process_message_charged};
use mo_heap::{BudgetLease, Heap, HeapError, MailboxHandle, ProcessPid, Value};
use mo_host::HostError;
use mo_host::http_server::alloc_accepted_exchange;

use crate::code_server::resolve_swap_entry_name;
use crate::spawn_seed::{SpawnSeedError, WorkerClosureSeed};
use crate::swap_state::{
    RetainedMailbox, SwapStateCtx, SwapStateError, verify_message_schema_equal,
};
use crate::{ControlledOutcome, Defect, Limits, RegState, VmStack, frame_size_bytes};

use super::mailbox::{commit_mailbox_transcode, validate_mailbox_transcode};
use super::types::{
    ChargedExitReason, ChildArg, ChildBudget, ChildSeed, ExitReason, LocalProc, LocalProcState,
    LocalWait, MailboxEntry, MailboxSlot, MessageEncoding, MetaWait, MonitorEntry,
    PROC_ERR_INVALID_TIMEOUT, PROC_ERR_NOT_ALIVE, PROC_ERR_NOT_OWNER, PROC_ERR_TOO_MANY_LINKS,
    PROC_ERR_TOO_MANY_MONITORS, ProcHeap, ProcMeta, ProcessOpRequest, ProcessesCap,
    RECV_ERR_CLOSED, RECV_ERR_TIMED_OUT, RecvWaiter, SEND_ERR_DEAD, SEND_ERR_FULL,
    SEND_ERR_TOO_LARGE, SPAWN_ERR_INVALID_OPTIONS, SPAWN_ERR_SHUTDOWN, SPAWN_ERR_TOO_MANY_CHILDREN,
    SPAWN_ERR_TOO_MANY_MAILBOXES, SWAP_ERR_ENTRY_NOT_FOUND, SWAP_ERR_NOT_OWNER,
    SWAP_ERR_SCHEMA_MISMATCH, SWAP_ERR_UNTRANSFERABLE_STATE, SendWaiter, SignalKind, SpawnJob,
    SpawnKind, StopWaiter, TimerEvent,
};
use super::{WorkerRuntime, complete_host_op};

impl WorkerRuntime<'_, '_, '_> {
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
            HostOpId::HttpListenerAcceptSpawn
            | HostOpId::HttpServerFakeOpen
            | HostOpId::HttpServerFakeWs
            | HostOpId::HttpBodyReaderNext
            | HostOpId::HttpWsReceive => self.handle_http_scheduler_op(pid, req),
            _ => unreachable!("non-process op dispatched to handle_process_op"),
        }
    }

    pub(super) fn bind_processes_cap(&mut self, val: &Value) -> Option<Arc<ProcessesCap>> {
        let cap = val.as_capability();
        let inner = cap
            .inner
            .downcast_ref::<Arc<ProcessesCap>>()
            .map(Arc::clone)?;
        let bound = inner.scheduler_id.load(Ordering::Acquire);
        if bound == 0 {
            if inner
                .scheduler_id
                .compare_exchange(0, self.scheduler_id, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
                && inner.scheduler_id.load(Ordering::Acquire) != self.scheduler_id
            {
                return None;
            }
            let can_switch_sim = self.driver.with_coord(|st, _| {
                st.track_bound_cap(&inner);
                st.live_children == 0 && st.mailboxes.is_empty()
            });
            if let Some(seed) = inner.simulated_seed
                && !self.forced_sim
                && !self.driver.is_simulated()
                && self.worker_id == 0
                && self.driver.active_workers() == 1
                && can_switch_sim
            {
                self.switch_real_to_sim(seed);
            }
            Some(inner)
        } else if bound == self.scheduler_id {
            Some(inner)
        } else {
            None
        }
    }

    fn op_simulated(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.driver.active_workers() > 1 || self.worker_id != 0 {
            self.fail_bug(
                pid,
                "Processes.simulated cannot be used after multi-worker execution has started",
            );
            return;
        }
        let seed = req.args[0].as_int() as u64;
        let can_switch = self
            .driver
            .read_coord(|st| st.live_children == 0 && st.mailboxes.is_empty());
        if !self.forced_sim && can_switch {
            self.switch_real_to_sim(seed);
        }
        let inner = Arc::new(ProcessesCap {
            scheduler_id: AtomicU64::new(self.scheduler_id),
            simulated_seed: Some(seed),
            budget: ChildBudget::root(),
        });
        self.driver.with_coord(|st, _| {
            st.track_bound_cap(&inner);
        });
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
            self.driver.read_coord(|st| st.procs.contains_key(&target))
        } else {
            false
        };
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Bool(alive));
    }

    fn op_max_children(&mut self, pid: u64, req: ProcessOpRequest) {
        let Some(cap) = self.bind_processes_cap(&req.args[0]) else {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_SHUTDOWN,
            );
            return;
        };
        let limit = req.args[1].as_int();
        if limit < 0 || limit > i64::from(cap.budget.limit) {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_INVALID_OPTIONS,
            );
            return;
        }
        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let ok_ty = self.file_for_gen(proc_gen).types.get(req.result_ty).cases[0].fields[0].ty;
        let narrowed = Arc::new(ProcessesCap {
            scheduler_id: AtomicU64::new(self.scheduler_id),
            simulated_seed: cap.simulated_seed,
            budget: cap.budget.narrow(limit as u32),
        });
        self.driver.with_coord(|st, _| {
            st.track_bound_cap(&narrowed);
        });
        let val = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let types = &self.file_for_gen(proc_gen).types;
            let heap = proc.heap.as_heap();
            heap.alloc_capability(Capability::Processes, ok_ty, Rc::new(narrowed))
                .and_then(|v| heap.make_result(types, req.result_ty, Ok(v)))
        };
        self.finish_op_result(pid, req.dest_reg, req.next_pc, val);
    }

    fn op_open_mailbox(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_none() {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_SHUTDOWN,
            );
            return;
        }
        let capacity = req.args[1].as_int();
        if capacity < 1 || capacity > MO_LIMIT_PROCESS_MAX_MAILBOX as i64 {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_INVALID_OPTIONS,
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
            self.fail_internal(pid, "missing tuple layout for open_mailbox");
            return;
        };

        let reserved = self.driver.with_coord(|st, _| {
            if !st.procs.contains_key(&pid) {
                return Err(None);
            }
            if st.mailboxes.len() >= MO_LIMIT_PROCESS_MAX_MAILBOXES as usize {
                return Err(Some(SPAWN_ERR_TOO_MANY_MAILBOXES));
            }
            let id = st.next_mailbox_id;
            st.next_mailbox_id += 1;
            let closed = Arc::new(AtomicBool::new(false));
            st.mailboxes.insert(
                id,
                MailboxSlot {
                    owner_pid: pid,
                    generation: proc_gen,
                    msg_ty,
                    capacity: capacity as usize,
                    queue: VecDeque::new(),
                    data_count: 0,
                    signal_count: 0,
                    closed: Arc::clone(&closed),
                    send_waiters: VecDeque::new(),
                    recv_waiter: None,
                    attached_monitors: BTreeSet::new(),
                },
            );
            if let Some(meta) = st.procs.get_mut(&pid) {
                meta.owned_mailboxes.push(id);
            }
            Ok((id, closed))
        });

        let (mailbox_id, closed) = match reserved {
            Ok(pair) => pair,
            Err(None) => return,
            Err(Some(tag)) => {
                self.finish_spawn_err(pid, req.dest_reg, req.result_ty, req.next_pc, tag);
                return;
            }
        };

        let pid_val = {
            let Some(proc) = self.procs.get(&pid) else {
                self.close_mailbox(mailbox_id);
                return;
            };
            let types = &self.file_for_gen(proc_gen).types;
            let heap = proc.heap.as_heap();
            let pid_cap = heap.alloc_capability(
                Capability::Pid,
                pid_ty,
                Rc::new(ProcessPid {
                    mailbox_id,
                    owner_pid: pid,
                    scheduler_id: self.scheduler_id,
                }),
            );
            pid_cap.and_then(|p| {
                let m = heap.alloc_capability(
                    Capability::Mailbox,
                    mbox_ty,
                    Rc::new(MailboxHandle {
                        mailbox_id,
                        owner_pid: pid,
                        scheduler_id: self.scheduler_id,
                        closed: Arc::clone(&closed),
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
                self.close_mailbox(mailbox_id);
                self.handle_oom(pid);
            }
        }
    }

    fn op_spawn(&mut self, pid: u64, req: ProcessOpRequest, linked: bool) {
        let Some(cap) = self.bind_processes_cap(&req.args[0]) else {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_SHUTDOWN,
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
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_INVALID_OPTIONS,
            );
            return;
        }
        let child_heap_limit = usize::try_from(max_heap_bytes)
            .unwrap_or(self.root_limits.heap_size)
            .min(self.root_limits.heap_size);

        let precheck_err = self.driver.read_coord(|st| {
            let parent_meta = st.procs.get(&pid)?;
            if st.live_children >= MO_LIMIT_PROCESS_MAX_CHILDREN as usize
                || (linked && parent_meta.links.len() >= MO_LIMIT_PROCESS_MAX_LINKS as usize)
                || !cap.budget.can_reserve()
            {
                Some(Ok(SPAWN_ERR_TOO_MANY_CHILDREN))
            } else if st.mailboxes.len() >= MO_LIMIT_PROCESS_MAX_MAILBOXES as usize {
                Some(Ok(SPAWN_ERR_TOO_MANY_MAILBOXES))
            } else {
                Some(Err(()))
            }
        });
        match precheck_err {
            None => return,
            Some(Ok(err_tag)) => {
                self.finish_spawn_err(pid, req.dest_reg, req.result_ty, req.next_pc, err_tag);
                return;
            }
            Some(Err(())) => {}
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
                self.finish_spawn_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    SPAWN_ERR_INVALID_OPTIONS,
                );
                return;
            }
        };

        if cap.simulated_seed.is_none() {
            self.maybe_start_workers();
        }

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

        let reserved = self.driver.with_coord(|st, sim| {
            if !st.procs.contains_key(&pid) {
                return Err(None);
            }
            if st.live_children >= MO_LIMIT_PROCESS_MAX_CHILDREN as usize
                || (linked
                    && st
                        .procs
                        .get(&pid)
                        .is_some_and(|p| p.links.len() >= MO_LIMIT_PROCESS_MAX_LINKS as usize))
            {
                return Err(Some(SPAWN_ERR_TOO_MANY_CHILDREN));
            }
            if st.mailboxes.len() >= MO_LIMIT_PROCESS_MAX_MAILBOXES as usize {
                return Err(Some(SPAWN_ERR_TOO_MANY_MAILBOXES));
            }
            if !cap.budget.try_reserve() {
                return Err(Some(SPAWN_ERR_TOO_MANY_CHILDREN));
            }
            let child_pid = st.next_pid;
            st.next_pid += 1;
            let mailbox_id = st.next_mailbox_id;
            st.next_mailbox_id += 1;
            st.live_children += 1;
            if parent_gen != st.current_gen_id {
                st.old_process_count += 1;
            }
            let closed = Arc::new(AtomicBool::new(false));
            st.mailboxes.insert(
                mailbox_id,
                MailboxSlot {
                    owner_pid: child_pid,
                    generation: parent_gen,
                    msg_ty: child_msg_ty,
                    capacity: capacity as usize,
                    queue: VecDeque::new(),
                    data_count: 0,
                    signal_count: 0,
                    closed: Arc::clone(&closed),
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
            st.procs.insert(
                child_pid,
                ProcMeta::new(
                    parent_gen,
                    if can_queue_remote {
                        None
                    } else {
                        Some(self.worker_id)
                    },
                    vec![mailbox_id],
                    links,
                    Some(Arc::clone(&cap.budget)),
                ),
            );
            if let Some(sim) = sim {
                sim.log(format!("spawn p{child_pid} from=p{pid} linked={linked}"));
            }
            Ok((child_pid, mailbox_id, closed))
        });

        let (child_pid, mailbox_id, closed) = match reserved {
            Ok(ids) => ids,
            Err(None) => {
                if can_queue_remote {
                    self.release_spawn_slot();
                }
                return;
            }
            Err(Some(err_tag)) => {
                if can_queue_remote {
                    self.release_spawn_slot();
                }
                self.finish_spawn_err(pid, req.dest_reg, req.result_ty, req.next_pc, err_tag);
                return;
            }
        };

        let types = &self.file_for_gen(parent_gen).types;
        let parent_result = {
            let Some(proc) = self.procs.get(&pid) else {
                if can_queue_remote {
                    self.release_spawn_slot();
                }
                self.rollback_unstarted_child(pid, child_pid, Some(mailbox_id), &cap.budget);
                return;
            };
            let heap = proc.heap.as_heap();
            heap.alloc_capability(
                Capability::Pid,
                ok_pid_ty,
                Rc::new(ProcessPid {
                    mailbox_id,
                    owner_pid: child_pid,
                    scheduler_id: self.scheduler_id,
                }),
            )
            .and_then(|v| heap.make_result(types, req.result_ty, Ok(v)))
        };
        let parent_val = match parent_result {
            Ok(v) => v,
            Err(_) => {
                if can_queue_remote {
                    self.release_spawn_slot();
                }
                self.rollback_unstarted_child(pid, child_pid, Some(mailbox_id), &cap.budget);
                self.handle_oom(pid);
                return;
            }
        };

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
            self.finish_op_ok(pid, req.dest_reg, req.next_pc, parent_val);
            self.push_spawn_job_reserved(SpawnJob {
                pid: child_pid,
                generation: parent_gen,
                child_heap_limit,
                seed_lease,
                kind: SpawnKind::Process {
                    mailbox_id,
                    closed,
                    seed,
                },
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
                ChildArg::Mailbox {
                    child_pid,
                    mailbox_id,
                    closed,
                },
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
                self.finish_op_ok(pid, req.dest_reg, req.next_pc, parent_val);
            }
            Err(reason) => {
                self.finish_op_ok(pid, req.dest_reg, req.next_pc, parent_val);
                self.terminate_process(child_pid, reason);
            }
        }
    }

    pub(super) fn init_child_stack(
        &mut self,
        gen_id: u64,
        seed: ChildSeed,
        child_heap: &Heap,
        child_limits: Limits,
        arg: ChildArg,
    ) -> Result<(VmStack, usize), ExitReason> {
        let seed_fn = match &seed {
            ChildSeed::Local(s) => s.function,
            ChildSeed::Send(s) => s.function,
        };
        let Some(code_gen) = self.code_server.get(gen_id) else {
            return Err(ExitReason::OutOfMemory);
        };
        let image = code_gen.image();
        if let Some(ref cell) = image.trace {
            let mut tr = cell.borrow_mut();
            if let Some(ref mut entered) = tr.entered
                && let Some(slot) = entered.get_mut(seed_fn as usize)
            {
                *slot = true;
            }
        }
        let fn_def = &image.file.functions[seed_fn as usize];
        let stack_bytes = frame_size_bytes(fn_def.register_types.len());
        if child_limits.call_depth < 1 || stack_bytes > child_limits.stack_size {
            return Err(ExitReason::stopped("out of stack"));
        }
        let first_arg = match arg {
            ChildArg::Mailbox {
                child_pid,
                mailbox_id,
                closed,
            } => child_heap
                .alloc_capability(
                    Capability::Mailbox,
                    fn_def.parameters[0].ty,
                    Rc::new(MailboxHandle {
                        mailbox_id,
                        owner_pid: child_pid,
                        scheduler_id: self.scheduler_id,
                        closed,
                        on_drop: Rc::clone(&self.dropped_mailboxes),
                    }),
                )
                .map_err(|_| ExitReason::OutOfMemory)?,
            ChildArg::HttpExchange(accepted) => {
                alloc_accepted_exchange(child_heap, fn_def.parameters[0].ty, accepted)
                    .map_err(|_| ExitReason::OutOfMemory)?
            }
        };
        let restore_res = match seed {
            ChildSeed::Local(s) => s.restore(child_heap, &image.file.types, self.host),
            ChildSeed::Send(s) => s.restore(child_heap, &image.file.types, self.host),
        };
        let closure_val = restore_res.map_err(|err| match err {
            SpawnSeedError::OutOfMemory | SpawnSeedError::ChildOutOfMemory => {
                ExitReason::OutOfMemory
            }
            _ => ExitReason::stopped("failed to restore worker closure"),
        })?;
        let mut stack =
            VmStack::with_initial_frame(&image.file, seed_fn, vec![first_arg], stack_bytes);
        let env_slot = fn_def.parameters.len();
        if env_slot < stack.regs.len() {
            stack.regs[env_slot] = closure_val;
            stack.states[env_slot] = RegState::Owned;
        }
        Ok((stack, stack_bytes))
    }

    pub(super) fn rollback_unstarted_child(
        &mut self,
        parent_pid: u64,
        child_pid: u64,
        mailbox_id: Option<u64>,
        budget: &Arc<ChildBudget>,
    ) {
        let active_workers = self.driver.active_workers();
        let mut wakes = Vec::new();
        self.driver.with_coord(|st, _| {
            if let Some(dead) = st.procs.remove(&child_pid) {
                st.live_children = st.live_children.saturating_sub(1);
                budget.release();
                if dead.generation != st.current_gen_id {
                    st.release_old_process_slot(&mut wakes, active_workers);
                }
            }
            if let Some(mbox_id) = mailbox_id
                && let Some(slot) = st.mailboxes.remove(&mbox_id)
            {
                slot.closed.store(true, Ordering::Release);
            }
            if let Some(parent) = st.procs.get_mut(&parent_pid) {
                parent.links.remove(&child_pid);
            }
        });
        self.deliver_wakes(wakes);
    }

    fn op_monitor(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_none() {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_ALIVE,
            );
            return;
        }
        let Some(mbox) = req.args[1]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
        else {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
            );
            return;
        };
        let mailbox_id = mbox.mailbox_id;
        if mbox.scheduler_id != self.scheduler_id || mbox.owner_pid != pid {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
            );
            return;
        }
        let target_pid = *req.args[2]
            .as_capability()
            .inner
            .downcast_ref::<u64>()
            .unwrap_or(&u64::MAX);

        let monitor_id = self.driver.with_coord(|st, _| {
            if !st.procs.contains_key(&pid) {
                return Err(None);
            }
            if !st.mailboxes.contains_key(&mailbox_id) {
                Err(Some(PROC_ERR_NOT_OWNER))
            } else if st.procs.get(&pid).is_some_and(|p| {
                p.outgoing_monitors.len() >= MO_LIMIT_PROCESS_MAX_MONITORS as usize
            }) || st.procs.get(&target_pid).is_some_and(|t| {
                t.incoming_monitors.len() >= MO_LIMIT_PROCESS_MAX_MONITORS as usize
            }) {
                Err(Some(PROC_ERR_TOO_MANY_MONITORS))
            } else {
                let id = st.next_monitor_id;
                st.next_monitor_id += 1;
                Ok(id)
            }
        });
        let monitor_id = match monitor_id {
            Ok(id) => id,
            Err(None) => return,
            Err(Some(tag)) => {
                self.finish_proc_err(pid, req.dest_reg, req.result_ty, req.next_pc, tag);
                return;
            }
        };

        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let ok_ty = self.file_for_gen(proc_gen).types.get(req.result_ty).cases[0].fields[0].ty;
        let res = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let types = &self.file_for_gen(proc_gen).types;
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

        enum MonitorCommit {
            Gone,
            TooMany,
            Attached,
        }
        let active_workers = self.driver.active_workers();
        let mut wakes = Vec::new();
        let commit = self.driver.with_coord(|st, mut sim| {
            if !st.procs.contains_key(&pid) || !st.mailboxes.contains_key(&mailbox_id) {
                return MonitorCommit::Gone;
            }
            if st.procs.get(&pid).is_some_and(|p| {
                p.outgoing_monitors.len() >= MO_LIMIT_PROCESS_MAX_MONITORS as usize
            }) {
                return MonitorCommit::TooMany;
            }
            if st.procs.contains_key(&target_pid) {
                if st.procs.get(&target_pid).is_some_and(|t| {
                    t.incoming_monitors.len() >= MO_LIMIT_PROCESS_MAX_MONITORS as usize
                }) {
                    return MonitorCommit::TooMany;
                }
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
                    .map(|c| c.reason.clone())
                    .unwrap_or(ExitReason::Killed);
                let charged = ChargedExitReason::charge(&st.root_budget, reason);
                if let Err(overflow_pid) = st.try_enqueue_signal(
                    &mut wakes,
                    mailbox_id,
                    SignalKind::Down {
                        monitor_id,
                        target_pid,
                        reason: charged,
                    },
                ) {
                    let mut q = VecDeque::new();
                    st.enqueue_overflow_victim(&mut wakes, &mut q, overflow_pid);
                    while let Some((vpid, vreason)) = q.pop_front() {
                        st.terminate_process(
                            &mut wakes,
                            vpid,
                            vreason,
                            active_workers,
                            sim.as_deref_mut(),
                        );
                    }
                }
            }
            MonitorCommit::Attached
        });
        match commit {
            MonitorCommit::Gone => {}
            MonitorCommit::TooMany => {
                self.finish_proc_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    PROC_ERR_TOO_MANY_MONITORS,
                );
                self.deliver_wakes(wakes);
            }
            MonitorCommit::Attached => {
                self.finish_op_ok(pid, req.dest_reg, req.next_pc, val);
                self.deliver_wakes(wakes);
            }
        }
    }

    fn op_demonitor(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_some()
            && let Some(&monitor_id) = req.args[1].as_capability().inner.downcast_ref::<u64>()
        {
            self.driver.with_coord(|st, _| {
                let allowed = st
                    .monitors
                    .get(&monitor_id)
                    .is_none_or(|e| e.watcher_pid == pid);
                if !allowed {
                    return;
                }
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
            });
        }
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
    }

    fn op_link(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_none() {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_ALIVE,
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
        let link_res = self.driver.with_coord(|st, _| {
            if !st.procs.contains_key(&pid) {
                return Err(None);
            }
            if !st.procs.contains_key(&target_pid) {
                return Err(Some(PROC_ERR_NOT_ALIVE));
            }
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
                    return Err(Some(PROC_ERR_TOO_MANY_LINKS));
                }
                if let Some(c) = st.procs.get_mut(&pid) {
                    c.links.insert(target_pid);
                }
                if let Some(t) = st.procs.get_mut(&target_pid) {
                    t.links.insert(pid);
                }
            }
            Ok(())
        });
        match link_res {
            Ok(()) => self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc),
            Err(None) => {}
            Err(Some(tag)) => {
                self.finish_proc_err(pid, req.dest_reg, req.result_ty, req.next_pc, tag);
            }
        }
    }

    fn op_unlink(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_some()
            && let Some(&target_pid) = req.args[1].as_capability().inner.downcast_ref::<u64>()
        {
            self.driver.with_coord(|st, _| {
                if let Some(c) = st.procs.get_mut(&pid) {
                    c.links.remove(&target_pid);
                }
                if let Some(t) = st.procs.get_mut(&target_pid) {
                    t.links.remove(&pid);
                }
            });
        }
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
    }

    fn op_stop(&mut self, pid: u64, req: ProcessOpRequest) {
        let timeout_us = req.args[2].as_duration();
        if timeout_us < 0 {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_INVALID_TIMEOUT,
            );
            return;
        }
        let Some(cap) = self.bind_processes_cap(&req.args[0]) else {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_ALIVE,
            );
            return;
        };
        let target_pid = *req.args[1]
            .as_capability()
            .inner
            .downcast_ref::<u64>()
            .unwrap_or(&u64::MAX);

        enum StopAction {
            Gone,
            Err(u32),
            KillSelf,
            KillNow,
            GracefulWait { timer_id: u64, deadline: u64 },
            OverflowDone,
        }

        let active_workers = self.driver.active_workers();
        let mut wakes = Vec::new();
        let now_us = self.driver.now_us();
        let reserved_timer_id = if timeout_us > 0 {
            Some(self.driver.next_timer_id())
        } else {
            None
        };
        let mut used_timer = false;

        let action = self.driver.with_coord(|st, mut sim| {
            if !st.procs.contains_key(&pid) {
                return StopAction::Gone;
            }
            if target_pid == st.active_main_pid {
                return StopAction::Err(PROC_ERR_NOT_OWNER);
            }
            let Some(target) = st.procs.get(&target_pid) else {
                return StopAction::Err(PROC_ERR_NOT_ALIVE);
            };
            let allowed = target.budget.as_ref().is_some_and(|tb| cap.budget.owns(tb));
            if !allowed {
                return StopAction::Err(PROC_ERR_NOT_OWNER);
            }
            if target_pid == pid {
                return StopAction::KillSelf;
            }
            let trap_mbox = target
                .active_trap_mailbox()
                .filter(|id| st.mailboxes.contains_key(id));
            if let Some(mbox_id) = trap_mbox
                && let Some(timer_id) = reserved_timer_id
            {
                let charged =
                    ChargedExitReason::charge(&st.root_budget, ExitReason::stopped("shutdown"));
                if let Err(overflow_pid) = st.try_enqueue_signal(
                    &mut wakes,
                    mbox_id,
                    SignalKind::Exit {
                        from_pid: pid,
                        reason: charged,
                    },
                ) {
                    let mut q = VecDeque::new();
                    st.enqueue_overflow_victim(&mut wakes, &mut q, overflow_pid);
                    while let Some((vpid, vreason)) = q.pop_front() {
                        st.terminate_process(
                            &mut wakes,
                            vpid,
                            vreason,
                            active_workers,
                            sim.as_deref_mut(),
                        );
                    }
                    StopAction::OverflowDone
                } else {
                    used_timer = true;
                    let deadline = now_us.saturating_add(timeout_us as u64);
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
        });

        if reserved_timer_id.is_some() && !used_timer {
            self.driver.dec_timer_count();
        }

        match action {
            StopAction::Gone => {}
            StopAction::Err(tag) => {
                self.finish_proc_err(pid, req.dest_reg, req.result_ty, req.next_pc, tag);
            }
            StopAction::KillSelf => {
                self.terminate_process(pid, ExitReason::Killed);
            }
            StopAction::KillNow => {
                self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
                self.terminate_process(target_pid, ExitReason::Killed);
            }
            StopAction::OverflowDone => {
                self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
                self.deliver_wakes(wakes);
            }
            StopAction::GracefulWait { timer_id, deadline } => {
                self.insert_reserved_timer(
                    deadline,
                    timer_id,
                    TimerEvent::StopEscalation { target_pid },
                );
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::Waiting(LocalWait::Stopping { timer_id });
                }
                self.deliver_wakes(wakes);
            }
        }
    }

    fn op_pid_alive(&mut self, pid: u64, req: ProcessOpRequest) {
        let alive = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<ProcessPid>()
            .is_some_and(|p| {
                p.scheduler_id == self.scheduler_id
                    && self.driver.read_coord(|st| {
                        st.mailboxes.contains_key(&p.mailbox_id)
                            && st.procs.contains_key(&p.owner_pid)
                    })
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

    fn encode_for_target_gen(
        &self,
        sender_gen: u64,
        target_gen: u64,
        arg_ty: u32,
        val: &Value,
    ) -> Result<MessageEncoding, SavedError> {
        let sender_types = &self.file_for_gen(sender_gen).types;
        if sender_gen == target_gen {
            encode_message_charged(
                &self.root_budget,
                sender_types,
                arg_ty,
                val,
                MO_LIMIT_PROCESS_MAX_MSG_BYTES as usize,
            )
            .map(MessageEncoding::SameGen)
        } else {
            encode_process_message_charged(
                &self.root_budget,
                sender_types,
                arg_ty,
                val,
                MO_LIMIT_PROCESS_MAX_MSG_BYTES as usize,
            )
            .map(MessageEncoding::CrossGen)
        }
    }

    fn op_pid_send(&mut self, pid: u64, req: ProcessOpRequest) {
        let Some(&target) = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<ProcessPid>()
        else {
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_DEAD);
            return;
        };
        if target.scheduler_id != self.scheduler_id {
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_DEAD);
            return;
        }
        let Some(sender_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let Some(mut expected_gen) = self
            .driver
            .read_coord(|st| st.mailboxes.get(&target.mailbox_id).map(|m| m.generation))
        else {
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_DEAD);
            return;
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
                    self.finish_send_err(
                        pid,
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                        SEND_ERR_TOO_LARGE,
                    );
                    return;
                }
                Err(SavedError::Memory) => {
                    self.handle_oom(pid);
                    return;
                }
                Err(_) => {
                    self.fail_internal(pid, "failed to encode process message");
                    return;
                }
            };

            let mut wakes = Vec::new();
            let send_res = self.driver.with_coord(|st, sim| {
                if !st.procs.contains_key(&pid) {
                    return None;
                }
                let res = match st.mailboxes.get(&target.mailbox_id) {
                    None => Ok(Err(SEND_ERR_DEAD)),
                    Some(m) if m.generation != expected_gen => Err(m.generation),
                    Some(m) if m.data_count >= m.capacity => Ok(Err(SEND_ERR_FULL)),
                    Some(_) => {
                        st.enqueue_data(&mut wakes, target.mailbox_id, pid, encoding, sim);
                        Ok(Ok(()))
                    }
                };
                Some(res)
            });
            match send_res {
                None => return,
                Some(Err(actual_gen)) => expected_gen = actual_gen,
                Some(Ok(Ok(()))) => {
                    self.deliver_wakes(wakes);
                    self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
                    return;
                }
                Some(Ok(Err(tag))) => {
                    self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, tag);
                    return;
                }
            }
        }
    }

    fn op_pid_send_wait(&mut self, pid: u64, req: ProcessOpRequest) {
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
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_DEAD);
            return;
        };
        if target.scheduler_id != self.scheduler_id {
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_DEAD);
            return;
        }
        let Some(sender_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let Some(mut expected_gen) = self
            .driver
            .read_coord(|st| st.mailboxes.get(&target.mailbox_id).map(|m| m.generation))
        else {
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_DEAD);
            return;
        };

        enum SendWaitRes {
            Gone,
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
                    self.finish_send_err(
                        pid,
                        req.dest_reg,
                        req.result_ty,
                        req.next_pc,
                        SEND_ERR_TOO_LARGE,
                    );
                    return;
                }
                Err(SavedError::Memory) => {
                    self.handle_oom(pid);
                    return;
                }
                Err(_) => {
                    self.fail_internal(pid, "failed to encode process message");
                    return;
                }
            };

            let mut wakes = Vec::new();
            let now_us = self.driver.now_us();
            let reserved_timer_id = if timeout_us > 0 {
                Some(self.driver.next_timer_id())
            } else {
                None
            };
            let mut used_timer = false;

            let res = self.driver.with_coord(|st, sim| {
                if !st.procs.contains_key(&pid) {
                    return SendWaitRes::Gone;
                }
                match st.mailboxes.get(&target.mailbox_id) {
                    None => SendWaitRes::Err(SEND_ERR_DEAD),
                    Some(m) if m.generation != expected_gen => SendWaitRes::Retry(m.generation),
                    Some(m) if m.data_count < m.capacity && m.send_waiters.is_empty() => {
                        st.enqueue_data(&mut wakes, target.mailbox_id, pid, encoding, sim);
                        SendWaitRes::Sent
                    }
                    Some(_) if timeout_us == 0 => SendWaitRes::Err(SEND_ERR_FULL),
                    Some(_) => {
                        let timer_id = reserved_timer_id
                            .unwrap_or_else(|| unreachable!("timeout_us > 0 reserves timer_id"));
                        used_timer = true;
                        let waiter_id = st.next_waiter_id;
                        st.next_waiter_id += 1;
                        let deadline = now_us.saturating_add(timeout_us as u64);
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
            });

            if reserved_timer_id.is_some() && !used_timer {
                self.driver.dec_timer_count();
            }

            match res {
                SendWaitRes::Gone => return,
                SendWaitRes::Retry(actual_gen) => expected_gen = actual_gen,
                SendWaitRes::Sent => {
                    self.deliver_wakes(wakes);
                    self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
                    return;
                }
                SendWaitRes::Err(tag) => {
                    self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, tag);
                    return;
                }
                SendWaitRes::Parked {
                    waiter_id,
                    timer_id,
                    deadline,
                } => {
                    self.insert_reserved_timer(
                        deadline,
                        timer_id,
                        TimerEvent::SendWaitTimeout {
                            pid,
                            mailbox_id: target.mailbox_id,
                            waiter_id,
                            dest_reg: req.dest_reg,
                            result_ty: req.result_ty,
                            next_pc: req.next_pc,
                        },
                    );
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

    fn op_mailbox_receive(&mut self, pid: u64, req: ProcessOpRequest, want_signals: bool) {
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
            self.finish_recv_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                RECV_ERR_CLOSED,
            );
            return;
        };
        let mailbox_id = mbox.mailbox_id;
        if mbox.scheduler_id != self.scheduler_id || mbox.owner_pid != pid {
            self.finish_recv_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                RECV_ERR_CLOSED,
            );
            return;
        }

        enum RecvAttempt {
            Gone,
            Closed,
            TimedOut,
            Crashed,
            Got(MailboxEntry),
            Parked { timer_id: u64, deadline: u64 },
        }

        let active_workers = self.driver.active_workers();
        let mut wakes = Vec::new();
        let now_us = self.driver.now_us();
        let reserved_timer_id = if timeout_us > 0 {
            Some(self.driver.next_timer_id())
        } else {
            None
        };
        let mut used_timer = false;

        let attempt = self.driver.with_coord(|st, mut sim| {
            if !st.procs.contains_key(&pid) {
                return RecvAttempt::Gone;
            }
            if !st.mailboxes.contains_key(&mailbox_id) {
                return RecvAttempt::Closed;
            }
            if let Some(entry) = st.pop_mailbox_entry(mailbox_id, want_signals, sim.as_deref_mut())
            {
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
                    return RecvAttempt::Crashed;
                }
                if matches!(entry, MailboxEntry::Data { .. }) {
                    st.drain_send_waiters(&mut wakes, mailbox_id, sim.as_deref_mut());
                }
                if let Some(sim) = sim {
                    sim.log(format!("recv p{pid} m{mailbox_id}"));
                }
                return RecvAttempt::Got(entry);
            }
            if timeout_us == 0 {
                return RecvAttempt::TimedOut;
            }
            let timer_id = reserved_timer_id
                .unwrap_or_else(|| unreachable!("timeout_us > 0 reserves timer_id"));
            used_timer = true;
            let deadline = now_us.saturating_add(timeout_us as u64);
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
        });

        if reserved_timer_id.is_some() && !used_timer {
            self.driver.dec_timer_count();
        }

        match attempt {
            RecvAttempt::Gone => {}
            RecvAttempt::Crashed => {
                self.deliver_wakes(wakes);
            }
            RecvAttempt::Closed => {
                self.finish_recv_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    RECV_ERR_CLOSED,
                );
            }
            RecvAttempt::TimedOut => {
                self.finish_recv_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    RECV_ERR_TIMED_OUT,
                );
            }
            RecvAttempt::Got(entry) => {
                self.deliver_wakes(wakes);
                let _ = self.decode_and_complete_receive(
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
                self.insert_reserved_timer(
                    deadline,
                    timer_id,
                    TimerEvent::ReceiveTimeout {
                        pid,
                        mailbox_id,
                        dest_reg: req.dest_reg,
                        result_ty: req.result_ty,
                        next_pc: req.next_pc,
                    },
                );
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::Waiting(LocalWait::Receive { timer_id });
                }
            }
        }
    }

    fn op_mailbox_trap_exits(&mut self, pid: u64, req: ProcessOpRequest) {
        let Some(mbox) = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
        else {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
            );
            return;
        };
        let mailbox_id = mbox.mailbox_id;
        if mbox.scheduler_id != self.scheduler_id || mbox.owner_pid != pid {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
            );
            return;
        }
        let enabled = req.args[1].as_bool();
        let ok = self.driver.with_coord(|st, _| {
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
        });
        if ok {
            self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
        } else {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
            );
        }
    }

    fn op_mailbox_len(&mut self, pid: u64, req: ProcessOpRequest) {
        let len = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
            .filter(|m| m.scheduler_id == self.scheduler_id && m.owner_pid == pid)
            .map_or(0, |m| {
                self.driver.read_coord(|st| {
                    st.mailboxes
                        .get(&m.mailbox_id)
                        .map_or(0, |slot| slot.data_count as i64)
                })
            });
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Int(len));
    }

    fn op_mailbox_close(&mut self, pid: u64, req: ProcessOpRequest) {
        if let Some(mbox) = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
            && mbox.scheduler_id == self.scheduler_id
            && mbox.owner_pid == pid
        {
            self.close_mailbox(mbox.mailbox_id);
        }
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
    }

    fn op_code_upgraded(&mut self, pid: u64, req: ProcessOpRequest) {
        let upgraded = if self.bind_processes_cap(&req.args[0]).is_some() {
            self.driver.read_coord(|st| {
                st.procs
                    .get(&pid)
                    .is_some_and(|m| m.generation != st.current_gen_id)
            })
        } else {
            false
        };
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Bool(upgraded));
    }

    fn op_process_swap(&mut self, pid: u64, req: ProcessOpRequest) {
        self.sync_code_server();
        let Some(mbox) = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
        else {
            self.finish_swap_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SWAP_ERR_NOT_OWNER,
            );
            return;
        };
        let primary_mailbox_id = mbox.mailbox_id;
        if mbox.scheduler_id != self.scheduler_id
            || mbox.owner_pid != pid
            || !self
                .driver
                .read_coord(|st| st.mailboxes.contains_key(&primary_mailbox_id))
        {
            self.finish_swap_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SWAP_ERR_NOT_OWNER,
            );
            return;
        }
        let Some((old_gen, proc_limits)) = self.procs.get(&pid).map(|p| (p.generation, p.limits))
        else {
            return;
        };
        let cur_gen = self.code_server.current_id();
        let Some(old_slot) = self.code_server.get(old_gen) else {
            self.finish_swap_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SWAP_ERR_ENTRY_NOT_FOUND,
            );
            return;
        };
        let Some(entry_name) = resolve_swap_entry_name(old_slot.file(), &req.args[1]) else {
            self.finish_swap_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SWAP_ERR_ENTRY_NOT_FOUND,
            );
            return;
        };
        let cur_slot = self.code_server.current();
        let Some(&new_fn_idx) = cur_slot.fn_by_name.get(&entry_name) else {
            self.finish_swap_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SWAP_ERR_ENTRY_NOT_FOUND,
            );
            return;
        };
        let cur_file = cur_slot.file();
        let cur_fn = &cur_file.functions[new_fn_idx as usize];
        if cur_fn.parameters.len() != 2
            || cur_file.types.get(cur_fn.parameters[0].ty).capability != Some(Capability::Mailbox)
            || cur_file.types.get(cur_fn.result_type).kind != mo_bytecode::TypeKind::Unit
        {
            self.finish_swap_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SWAP_ERR_SCHEMA_MISMATCH,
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
                self.finish_swap_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    SWAP_ERR_SCHEMA_MISMATCH,
                );
                return;
            }
        };

        let stack_bytes = frame_size_bytes(cur_fn.register_types.len());
        if proc_limits.call_depth < 1 || stack_bytes > proc_limits.stack_size {
            self.fail_bug(pid, "out of stack");
            return;
        }

        let new_heap = Heap::with_budget_and_hash_key(
            self.root_budget.child(proc_limits.heap_size),
            self.root_hash_key,
        );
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
                self.scheduler_id,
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
                self.finish_swap_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    SWAP_ERR_NOT_OWNER,
                );
                return;
            }
            Err(SwapStateError::SchemaMismatch) => {
                self.finish_swap_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    SWAP_ERR_SCHEMA_MISMATCH,
                );
                return;
            }
            Err(SwapStateError::UntransferableState) => {
                self.finish_swap_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    SWAP_ERR_UNTRANSFERABLE_STATE,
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
                        self.finish_swap_err(
                            pid,
                            req.dest_reg,
                            req.result_ty,
                            req.next_pc,
                            SWAP_ERR_SCHEMA_MISMATCH,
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

        let active_workers = self.driver.active_workers();
        let mut wakes = Vec::new();
        let commit_res = self.driver.with_coord(|st, sim| {
            if !st.procs.contains_key(&pid) {
                return None;
            }
            for (rm, schema) in &retained_schemas {
                let Some(slot) = st.mailboxes.get(&rm.mailbox_id) else {
                    return Some(Err(SWAP_ERR_NOT_OWNER));
                };
                if slot.owner_pid != pid {
                    return Some(Err(SWAP_ERR_NOT_OWNER));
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
                    return Some(Err(SWAP_ERR_SCHEMA_MISMATCH));
                }
            }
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
            }
            if old_gen != cur_gen {
                st.release_old_process_slot(&mut wakes, active_workers);
            }
            if let Some(sim) = sim {
                sim.code_swap_sent.remove(&pid);
                sim.log(format!("swap_ok p{pid} entry={entry_name}"));
            }
            Some(Ok(()))
        });

        match commit_res {
            None => return,
            Some(Err(err_tag)) => {
                self.finish_swap_err(pid, req.dest_reg, req.result_ty, req.next_pc, err_tag);
                return;
            }
            Some(Ok(())) => {}
        }

        if let Some(ref cell) = self.code_server.current().image().trace {
            let mut tr = cell.borrow_mut();
            if let Some(ref mut entered) = tr.entered
                && let Some(slot) = entered.get_mut(new_fn_idx as usize)
            {
                *slot = true;
            }
        }

        self.deliver_wakes(wakes);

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

    pub(super) fn finish_op_ok(&mut self, pid: u64, dest_reg: u32, next_pc: u32, val: Value) {
        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let file = self.code_server.file_for(proc_gen);
        if let Some(proc) = self.procs.get_mut(&pid) {
            complete_host_op(file, proc, dest_reg, next_pc, val);
            self.ready.push_back(pid);
        }
    }

    pub(super) fn finish_op_result(
        &mut self,
        pid: u64,
        dest_reg: u32,
        next_pc: u32,
        res: Result<Value, HeapError>,
    ) {
        match res {
            Ok(val) => self.finish_op_ok(pid, dest_reg, next_pc, val),
            Err(_) => self.handle_oom(pid),
        }
    }

    pub(super) fn finish_ok_unit(&mut self, pid: u64, dest_reg: u32, result_ty: u32, next_pc: u32) {
        let res = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let types = &self.file_for_gen(proc.generation).types;
            proc.heap
                .as_heap()
                .make_result(types, result_ty, Ok(Value::Unit))
        };
        self.finish_op_result(pid, dest_reg, next_pc, res);
    }

    pub(super) fn finish_unit_enum_err(
        &mut self,
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        tag: u32,
        push_ready: bool,
    ) {
        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let types = &self.file_for_gen(proc_gen).types;
        let err_ty = types.get(result_ty).cases[1].fields[0].ty;
        let res = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let heap = proc.heap.as_heap();
            heap.make_case(types, err_ty, tag, Vec::new())
                .and_then(|e| heap.make_result(types, result_ty, Err(e)))
        };
        match res {
            Ok(val) => {
                let file = self.code_server.file_for(proc_gen);
                if let Some(proc) = self.procs.get_mut(&pid) {
                    complete_host_op(file, proc, dest_reg, next_pc, val);
                    if push_ready {
                        self.ready.push_back(pid);
                    }
                }
            }
            Err(_) => self.handle_oom(pid),
        }
    }

    pub(super) fn finish_swap_err(
        &mut self,
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        tag: u32,
    ) {
        self.finish_unit_enum_err(pid, dest_reg, result_ty, next_pc, tag, true);
    }

    pub(super) fn finish_send_err(
        &mut self,
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        tag: u32,
    ) {
        self.finish_unit_enum_err(pid, dest_reg, result_ty, next_pc, tag, true);
    }

    pub(super) fn finish_recv_err(
        &mut self,
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        tag: u32,
    ) {
        self.finish_unit_enum_err(pid, dest_reg, result_ty, next_pc, tag, true);
    }

    pub(super) fn write_recv_err_no_push(
        &mut self,
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        tag: u32,
    ) {
        self.finish_unit_enum_err(pid, dest_reg, result_ty, next_pc, tag, false);
    }

    pub(super) fn finish_spawn_err(
        &mut self,
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        tag: u32,
    ) {
        self.finish_unit_enum_err(pid, dest_reg, result_ty, next_pc, tag, true);
    }

    pub(super) fn finish_proc_err(
        &mut self,
        pid: u64,
        dest_reg: u32,
        result_ty: u32,
        next_pc: u32,
        tag: u32,
    ) {
        self.finish_unit_enum_err(pid, dest_reg, result_ty, next_pc, tag, true);
    }

    pub(super) fn handle_oom(&mut self, pid: u64) {
        if self.worker_id == 0 && pid == self.active_main_pid {
            let defect = self.build_proc_defect(
                pid,
                "running out of memory".to_string(),
                Some("--max-heap"),
                self.root_limits.heap_size,
                None,
            );
            self.root_outcome = Some(ControlledOutcome::Stopped(defect));
        } else {
            self.terminate_process(pid, ExitReason::OutOfMemory);
        }
    }

    pub(super) fn fail_bug(&mut self, pid: u64, reason: &str) {
        if self.worker_id == 0 && pid == self.active_main_pid {
            let defect = self.build_proc_defect(pid, reason.to_string(), None, 0, None);
            self.root_outcome = Some(ControlledOutcome::Stopped(defect));
        } else {
            self.terminate_process(pid, ExitReason::stopped(reason));
        }
    }

    pub(super) fn fail_internal(&mut self, pid: u64, reason: &str) {
        self.fail_bug(pid, reason);
    }

    pub(super) fn handle_host_error(&mut self, pid: u64, err: HostError) {
        if self.worker_id == 0 && pid == self.active_main_pid {
            let defect = match err {
                HostError::OutOfMemory {
                    value_bytes_limit: false,
                } => self.build_proc_defect(
                    pid,
                    "running out of memory".to_string(),
                    Some("--max-heap"),
                    self.root_limits.heap_size,
                    None,
                ),
                HostError::OutOfMemory {
                    value_bytes_limit: true,
                } => self.build_proc_defect(
                    pid,
                    "running out of memory: MO_LIMIT_VALUE_BYTES".to_string(),
                    None,
                    0,
                    None,
                ),
                HostError::Bug { reason, detail } => {
                    self.build_proc_defect(pid, reason.to_string(), None, 0, detail)
                }
                HostError::Internal { reason } => {
                    self.build_proc_defect(pid, reason.to_string(), None, 0, None)
                }
                HostError::UnimplementedCapability(cap) => self.build_proc_defect(
                    pid,
                    format!("unimplemented capability: {}", cap.name()),
                    None,
                    0,
                    None,
                ),
            };
            self.root_outcome = Some(ControlledOutcome::Stopped(defect));
        } else {
            let reason = match err {
                HostError::OutOfMemory { .. } => ExitReason::OutOfMemory,
                HostError::Bug { reason, .. } | HostError::Internal { reason } => {
                    ExitReason::stopped(reason)
                }
                HostError::UnimplementedCapability(cap) => {
                    ExitReason::stopped(format!("unimplemented capability: {}", cap.name()))
                }
            };
            self.terminate_process(pid, reason);
        }
    }

    pub(super) fn build_proc_defect(
        &self,
        pid: u64,
        reason: String,
        limit_name: Option<&'static str>,
        limit: usize,
        detail: Option<String>,
    ) -> Defect {
        let Some(proc) = self.procs.get(&pid) else {
            return Defect {
                reason,
                limit_name,
                limit,
                detail,
                frames: Vec::new(),
                variables: Vec::new(),
                variables_unavailable: false,
            };
        };
        crate::build_defect_from_stack(
            self.file_for_gen(proc.generation),
            &proc.stack,
            reason,
            limit_name,
            limit,
            detail,
        )
    }
}
