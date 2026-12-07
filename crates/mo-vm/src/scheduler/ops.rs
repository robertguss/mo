use std::cell::Cell;
use std::collections::{BTreeSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use mo_bytecode::Capability;
use mo_def::HostOpId;
use mo_def::limits::{
    MO_LIMIT_PROCESS_MAX_CHILDREN, MO_LIMIT_PROCESS_MAX_LINKS, MO_LIMIT_PROCESS_MAX_MAILBOX,
    MO_LIMIT_PROCESS_MAX_MAILBOXES, MO_LIMIT_PROCESS_MAX_MONITORS, MO_LIMIT_PROCESS_MAX_MSG_BYTES,
};
use mo_heap::saved::{SavedError, encode_message, encode_process_message};
use mo_heap::{Heap, HeapError, MailboxHandle, ProcessPid, Value};
use mo_host::HostError;

use crate::code_server::resolve_swap_entry_name;
use crate::spawn_seed::{SpawnSeedError, WorkerClosureSeed};
use crate::swap_state::{
    RetainedMailbox, SwapStateCtx, SwapStateError, verify_message_schema_equal,
};
use crate::{ControlledOutcome, Defect, Limits, RegState, VmStack, frame_size_bytes};

use super::mailbox::{commit_mailbox_transcode, validate_mailbox_transcode};
use super::sim::{SchedulerDriver, SimDriver};
use super::types::{
    ChildBudget, ExitReason, MailboxEntry, MailboxSlot, MessageEncoding, MonitorEntry,
    PROC_ERR_INVALID_TIMEOUT, PROC_ERR_NOT_ALIVE, PROC_ERR_NOT_OWNER, PROC_ERR_TOO_MANY_LINKS,
    PROC_ERR_TOO_MANY_MONITORS, ProcHeap, ProcState, ProcessOpRequest, ProcessVm, ProcessesCap,
    RECV_ERR_CLOSED, RECV_ERR_TIMED_OUT, RecvWaiter, SEND_ERR_DEAD, SEND_ERR_FULL,
    SEND_ERR_TOO_LARGE, SPAWN_ERR_INVALID_OPTIONS, SPAWN_ERR_SHUTDOWN, SPAWN_ERR_TOO_MANY_CHILDREN,
    SPAWN_ERR_TOO_MANY_MAILBOXES, SWAP_ERR_ENTRY_NOT_FOUND, SWAP_ERR_NOT_OWNER,
    SWAP_ERR_SCHEMA_MISMATCH, SWAP_ERR_UNTRANSFERABLE_STATE, SendWaiter, SignalKind, StopWaiter,
    TimerEvent, WaitState,
};
use super::{Scheduler, complete_host_op};

impl Scheduler<'_, '_, '_> {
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

    pub(super) fn track_bound_cap(&mut self, cap: &Arc<ProcessesCap>) {
        let ptr = Arc::as_ptr(cap);
        if !self.bound_caps.iter().any(|c| Arc::as_ptr(c) == ptr) {
            self.bound_caps.push(Arc::clone(cap));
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
            self.track_bound_cap(&inner);
            if let Some(seed) = inner.simulated_seed
                && !self.forced_sim
                && !self.driver.is_simulated()
                && self.live_children == 0
                && self.mailboxes.is_empty()
            {
                self.driver = SchedulerDriver::Simulated(SimDriver::new(seed));
            }
            Some(inner)
        } else if bound == self.scheduler_id {
            Some(inner)
        } else {
            None
        }
    }

    fn op_simulated(&mut self, pid: u64, req: ProcessOpRequest) {
        let seed = req.args[0].as_int() as u64;
        if !self.forced_sim && self.live_children == 0 && self.mailboxes.is_empty() {
            self.driver = SchedulerDriver::Simulated(SimDriver::new(seed));
        }
        let inner = Arc::new(ProcessesCap {
            scheduler_id: AtomicU64::new(self.scheduler_id),
            simulated_seed: Some(seed),
            budget: ChildBudget::root(),
        });
        self.track_bound_cap(&inner);
        let Some(proc) = self.procs.get_mut(&pid) else {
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
        let Some(proc) = self.procs.get_mut(&pid) else {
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
            self.procs.contains_key(&target)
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
        let file = self.file_for_proc(pid);
        let ok_ty = file.types.get(req.result_ty).cases[0].fields[0].ty;
        let narrowed = Arc::new(ProcessesCap {
            scheduler_id: AtomicU64::new(self.scheduler_id),
            simulated_seed: cap.simulated_seed,
            budget: cap.budget.narrow(limit as u32),
        });
        self.track_bound_cap(&narrowed);
        let val = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let types = &self.file_for_proc(pid).types;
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
        if self.mailboxes.len() >= MO_LIMIT_PROCESS_MAX_MAILBOXES as usize {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_TOO_MANY_MAILBOXES,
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

        let mailbox_id = self.next_mailbox_id;
        self.next_mailbox_id += 1;
        let closed = Rc::new(Cell::new(false));
        let pid_val = {
            let Some(proc) = self.procs.get(&pid) else {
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
                        closed: Rc::clone(&closed),
                        on_drop: Rc::clone(&self.dropped_mailboxes),
                    }),
                )?;
                let tup = heap.construct(types, tuple_layout, vec![p, m])?;
                heap.make_result(types, req.result_ty, Ok(tup))
            })
        };
        match pid_val {
            Ok(val) => {
                self.mailboxes.insert(
                    mailbox_id,
                    MailboxSlot {
                        owner_pid: pid,
                        generation: proc_gen,
                        msg_ty,
                        capacity: capacity as usize,
                        queue: VecDeque::new(),
                        data_count: 0,
                        signal_count: 0,
                        closed,
                        send_waiters: VecDeque::new(),
                        recv_waiter: None,
                        attached_monitors: BTreeSet::new(),
                    },
                );
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.owned_mailboxes.push(mailbox_id);
                }
                self.finish_op_ok(pid, req.dest_reg, req.next_pc, val);
            }
            Err(_) => {
                closed.set(true);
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
        if self.live_children >= MO_LIMIT_PROCESS_MAX_CHILDREN as usize || !cap.budget.can_reserve()
        {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_TOO_MANY_CHILDREN,
            );
            return;
        }
        if linked
            && self
                .procs
                .get(&pid)
                .is_some_and(|p| p.links.len() >= MO_LIMIT_PROCESS_MAX_LINKS as usize)
        {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_TOO_MANY_CHILDREN,
            );
            return;
        }
        if self.mailboxes.len() >= MO_LIMIT_PROCESS_MAX_MAILBOXES as usize {
            self.finish_spawn_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                SPAWN_ERR_TOO_MANY_MAILBOXES,
            );
            return;
        }

        let child_heap_limit = usize::try_from(max_heap_bytes)
            .unwrap_or(self.root_limits.heap_size)
            .min(self.root_limits.heap_size);

        let Some(parent_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let seed_res = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let file = self
                .code_server
                .get(parent_gen)
                .map_or_else(|| self.code_server.current().file(), |g| g.file());
            WorkerClosureSeed::snapshot(
                proc.heap.as_heap(),
                file,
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

        let child_pid = self.next_pid;
        self.next_pid += 1;
        let mailbox_id = self.next_mailbox_id;
        self.next_mailbox_id += 1;
        let closed = Rc::new(Cell::new(false));
        let (ok_pid_ty, msg_ty) = {
            let types = &self.file_for_gen(parent_gen).types;
            let pid_ty = types.get(req.result_ty).cases[0].fields[0].ty;
            let msg_ty = types.get(pid_ty).parameters[0];
            (pid_ty, msg_ty)
        };

        let parent_result = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let types = &self.file_for_gen(parent_gen).types;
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
                self.handle_oom(pid);
                return;
            }
        };

        cap.budget.reserve();
        self.live_children += 1;
        if parent_gen != self.code_server.current_id() {
            self.old_process_count += 1;
        }
        self.trace_scheduling = true;

        self.mailboxes.insert(
            mailbox_id,
            MailboxSlot {
                owner_pid: child_pid,
                generation: parent_gen,
                msg_ty,
                capacity: capacity as usize,
                queue: VecDeque::new(),
                data_count: 0,
                signal_count: 0,
                closed: Rc::clone(&closed),
                send_waiters: VecDeque::new(),
                recv_waiter: None,
                attached_monitors: BTreeSet::new(),
            },
        );

        let child_limits = Limits {
            stack_size: self.root_limits.stack_size,
            call_depth: self.root_limits.call_depth,
            heap_size: child_heap_limit,
        };
        let child_heap = Heap::new_with_hash_key(child_heap_limit, self.root_hash_key);

        let child_init = match seed_opt {
            None => Err(ExitReason::OutOfMemory),
            Some(seed) => self.init_child_stack(
                parent_gen,
                seed,
                &child_heap,
                child_limits,
                child_pid,
                mailbox_id,
                &closed,
            ),
        };

        let mut links = BTreeSet::new();
        if linked {
            links.insert(pid);
            if let Some(parent) = self.procs.get_mut(&pid) {
                parent.links.insert(child_pid);
            }
        }
        if let SchedulerDriver::Simulated(sim) = &mut self.driver {
            sim.log(format!("spawn p{child_pid} from=p{pid} linked={linked}"));
        }

        match child_init {
            Ok((stack, stack_bytes)) => {
                self.procs.insert(
                    child_pid,
                    ProcessVm {
                        generation: parent_gen,
                        code_swap_pending: false,
                        heap: ProcHeap::Owned(child_heap),
                        limits: child_limits,
                        stack,
                        stack_bytes,
                        state: ProcState::Runnable,
                        owned_mailboxes: vec![mailbox_id],
                        trap_exits_mailboxes: Vec::new(),
                        links,
                        outgoing_monitors: BTreeSet::new(),
                        incoming_monitors: BTreeSet::new(),
                        stop_waiters: Vec::new(),
                        budget: Some(Arc::clone(&cap.budget)),
                    },
                );
                self.ready_queue.push_back(child_pid);
                self.finish_op_ok(pid, req.dest_reg, req.next_pc, parent_val);
            }
            Err(reason) => {
                self.procs.insert(
                    child_pid,
                    ProcessVm {
                        generation: parent_gen,
                        code_swap_pending: false,
                        heap: ProcHeap::Owned(child_heap),
                        limits: child_limits,
                        stack: VmStack {
                            frames: Vec::new(),
                            regs: Vec::new(),
                            states: Vec::new(),
                            scratch_args: Vec::new(),
                        },
                        stack_bytes: 0,
                        state: ProcState::Runnable,
                        owned_mailboxes: vec![mailbox_id],
                        trap_exits_mailboxes: Vec::new(),
                        links,
                        outgoing_monitors: BTreeSet::new(),
                        incoming_monitors: BTreeSet::new(),
                        stop_waiters: Vec::new(),
                        budget: Some(Arc::clone(&cap.budget)),
                    },
                );
                self.finish_op_ok(pid, req.dest_reg, req.next_pc, parent_val);
                self.terminate_process(child_pid, reason);
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "initializing a child process stack binds generation, closure seed, heap, limits, ids, and close flag"
    )]
    fn init_child_stack(
        &mut self,
        gen_id: u64,
        seed: WorkerClosureSeed,
        child_heap: &Heap,
        child_limits: Limits,
        child_pid: u64,
        mailbox_id: u64,
        closed: &Rc<Cell<bool>>,
    ) -> Result<(VmStack, usize), ExitReason> {
        let seed_fn = seed.function;
        let image = self.code_server.image_for(gen_id);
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
        let mbox_val = child_heap
            .alloc_capability(
                Capability::Mailbox,
                fn_def.parameters[0].ty,
                Rc::new(MailboxHandle {
                    mailbox_id,
                    owner_pid: child_pid,
                    scheduler_id: self.scheduler_id,
                    closed: Rc::clone(closed),
                    on_drop: Rc::clone(&self.dropped_mailboxes),
                }),
            )
            .map_err(|_| ExitReason::OutOfMemory)?;
        let closure_val = seed
            .restore(child_heap, &image.file.types, self.host)
            .map_err(|err| match err {
                SpawnSeedError::OutOfMemory | SpawnSeedError::ChildOutOfMemory => {
                    ExitReason::OutOfMemory
                }
                _ => ExitReason::stopped("failed to restore worker closure"),
            })?;
        let mut stack =
            VmStack::with_initial_frame(&image.file, seed_fn, vec![mbox_val], stack_bytes);
        let env_slot = fn_def.parameters.len();
        if env_slot < stack.regs.len() {
            stack.regs[env_slot] = closure_val;
            stack.states[env_slot] = RegState::Owned;
        }
        Ok((stack, stack_bytes))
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
        if mbox.scheduler_id != self.scheduler_id
            || mbox.owner_pid != pid
            || !self.mailboxes.contains_key(&mailbox_id)
        {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
            );
            return;
        }
        if self
            .procs
            .get(&pid)
            .is_some_and(|p| p.outgoing_monitors.len() >= MO_LIMIT_PROCESS_MAX_MONITORS as usize)
        {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_TOO_MANY_MONITORS,
            );
            return;
        }
        let target_pid = *req.args[2]
            .as_capability()
            .inner
            .downcast_ref::<u64>()
            .unwrap_or(&u64::MAX);

        let monitor_id = self.next_monitor_id;
        self.next_monitor_id += 1;

        let ok_ty = self.file_for_proc(pid).types.get(req.result_ty).cases[0].fields[0].ty;
        let res = {
            let Some(proc) = self.procs.get(&pid) else {
                return;
            };
            let types = &self.file_for_proc(pid).types;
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

        if self.procs.contains_key(&target_pid) {
            self.monitors.insert(
                monitor_id,
                MonitorEntry {
                    watcher_pid: pid,
                    dest_mailbox_id: mailbox_id,
                    target_pid,
                },
            );
            if let Some(watcher) = self.procs.get_mut(&pid) {
                watcher.outgoing_monitors.insert(monitor_id);
            }
            if let Some(target) = self.procs.get_mut(&target_pid) {
                target.incoming_monitors.insert(monitor_id);
            }
            if let Some(slot) = self.mailboxes.get_mut(&mailbox_id) {
                slot.attached_monitors.insert(monitor_id);
            }
            self.finish_op_ok(pid, req.dest_reg, req.next_pc, val);
        } else {
            let reason = self
                .last_exit_reasons
                .get(&target_pid)
                .cloned()
                .unwrap_or(ExitReason::Killed);
            self.finish_op_ok(pid, req.dest_reg, req.next_pc, val);
            self.enqueue_signal(
                mailbox_id,
                SignalKind::Down {
                    monitor_id,
                    target_pid,
                    reason,
                },
            );
        }
    }

    fn op_demonitor(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_some()
            && let Some(&monitor_id) = req.args[1].as_capability().inner.downcast_ref::<u64>()
        {
            if let Some(entry) = self.monitors.get(&monitor_id)
                && entry.watcher_pid != pid
            {
                self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
                return;
            }
            if let Some(entry) = self.monitors.remove(&monitor_id) {
                if let Some(w) = self.procs.get_mut(&entry.watcher_pid) {
                    w.outgoing_monitors.remove(&monitor_id);
                }
                if let Some(t) = self.procs.get_mut(&entry.target_pid) {
                    t.incoming_monitors.remove(&monitor_id);
                }
                if let Some(slot) = self.mailboxes.get_mut(&entry.dest_mailbox_id) {
                    slot.attached_monitors.remove(&monitor_id);
                }
            }
            if let Some(proc) = self.procs.get(&pid) {
                let owned = proc.owned_mailboxes.clone();
                for mbox_id in owned {
                    if let Some(slot) = self.mailboxes.get_mut(&mbox_id) {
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
        if !self.procs.contains_key(&target_pid) {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_ALIVE,
            );
            return;
        }
        let already_linked = self
            .procs
            .get(&pid)
            .is_some_and(|p| p.links.contains(&target_pid));
        if !already_linked {
            let caller_full = self
                .procs
                .get(&pid)
                .is_some_and(|p| p.links.len() >= MO_LIMIT_PROCESS_MAX_LINKS as usize);
            let target_full = self
                .procs
                .get(&target_pid)
                .is_some_and(|p| p.links.len() >= MO_LIMIT_PROCESS_MAX_LINKS as usize);
            if caller_full || target_full {
                self.finish_proc_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    PROC_ERR_TOO_MANY_LINKS,
                );
                return;
            }
            if let Some(caller) = self.procs.get_mut(&pid) {
                caller.links.insert(target_pid);
            }
            if let Some(target) = self.procs.get_mut(&target_pid) {
                target.links.insert(pid);
            }
        }
        self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
    }

    fn op_unlink(&mut self, pid: u64, req: ProcessOpRequest) {
        if self.bind_processes_cap(&req.args[0]).is_some()
            && let Some(&target_pid) = req.args[1].as_capability().inner.downcast_ref::<u64>()
        {
            if let Some(caller) = self.procs.get_mut(&pid) {
                caller.links.remove(&target_pid);
            }
            if let Some(target) = self.procs.get_mut(&target_pid) {
                target.links.remove(&pid);
            }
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
        if target_pid == self.active_main_pid {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
            );
            return;
        }
        let Some(target_proc) = self.procs.get(&target_pid) else {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_ALIVE,
            );
            return;
        };
        let allowed = target_proc
            .budget
            .as_ref()
            .is_some_and(|tb| cap.budget.owns(tb));
        if !allowed {
            self.finish_proc_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                PROC_ERR_NOT_OWNER,
            );
            return;
        }
        if target_pid == pid {
            self.terminate_process(pid, ExitReason::Killed);
            return;
        }
        let trap_mbox = target_proc
            .active_trap_mailbox()
            .filter(|id| self.mailboxes.contains_key(id));
        if let Some(mbox_id) = trap_mbox
            && timeout_us > 0
        {
            if let Err(overflow_pid) = self.try_enqueue_signal(
                mbox_id,
                SignalKind::Exit {
                    from_pid: pid,
                    reason: ExitReason::stopped("shutdown"),
                },
            ) {
                self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
                self.handle_signal_overflow(overflow_pid);
                return;
            }
            let deadline = self.driver.now_us().saturating_add(timeout_us as u64);
            let timer_id = self.schedule_timer(deadline, TimerEvent::StopEscalation { target_pid });
            if let Some(target) = self.procs.get_mut(&target_pid) {
                target.stop_waiters.push(StopWaiter {
                    caller_pid: pid,
                    dest_reg: req.dest_reg,
                    result_ty: req.result_ty,
                    next_pc: req.next_pc,
                    timer_id,
                });
            }
            if let Some(caller) = self.procs.get_mut(&pid) {
                caller.state = ProcState::Waiting(WaitState::Stopping {
                    target_pid,
                    timer_id,
                });
            }
            return;
        }

        self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
        self.terminate_process(target_pid, ExitReason::Killed);
    }

    fn op_pid_alive(&mut self, pid: u64, req: ProcessOpRequest) {
        let alive = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<ProcessPid>()
            .is_some_and(|p| {
                p.scheduler_id == self.scheduler_id
                    && self.mailboxes.contains_key(&p.mailbox_id)
                    && self.procs.contains_key(&p.owner_pid)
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
        let Some(slot_gen) = self.mailboxes.get(&target.mailbox_id).map(|m| m.generation) else {
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_DEAD);
            return;
        };
        let Some(sender_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let sender_types = &self.file_for_gen(sender_gen).types;
        let encoded = if sender_gen == slot_gen {
            encode_message(
                sender_types,
                req.arg_types[1],
                &req.args[1],
                MO_LIMIT_PROCESS_MAX_MSG_BYTES as usize,
            )
            .map(MessageEncoding::SameGen)
        } else {
            encode_process_message(
                sender_types,
                req.arg_types[1],
                &req.args[1],
                MO_LIMIT_PROCESS_MAX_MSG_BYTES as usize,
            )
            .map(MessageEncoding::CrossGen)
        };
        let bytes = match encoded {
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
            Err(_) => {
                self.fail_internal(pid, "failed to encode process message");
                return;
            }
        };
        let is_full = self
            .mailboxes
            .get(&target.mailbox_id)
            .is_none_or(|m| m.data_count >= m.capacity);
        if is_full {
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_FULL);
            return;
        }
        self.enqueue_data(target.mailbox_id, pid, bytes);
        self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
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
        let Some(slot_gen) = self.mailboxes.get(&target.mailbox_id).map(|m| m.generation) else {
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_DEAD);
            return;
        };
        let Some(sender_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let sender_types = &self.file_for_gen(sender_gen).types;
        let encoded = if sender_gen == slot_gen {
            encode_message(
                sender_types,
                req.arg_types[1],
                &req.args[1],
                MO_LIMIT_PROCESS_MAX_MSG_BYTES as usize,
            )
            .map(MessageEncoding::SameGen)
        } else {
            encode_process_message(
                sender_types,
                req.arg_types[1],
                &req.args[1],
                MO_LIMIT_PROCESS_MAX_MSG_BYTES as usize,
            )
            .map(MessageEncoding::CrossGen)
        };
        let bytes = match encoded {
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
            Err(_) => {
                self.fail_internal(pid, "failed to encode process message");
                return;
            }
        };
        let has_room = self
            .mailboxes
            .get(&target.mailbox_id)
            .is_some_and(|m| m.data_count < m.capacity && m.send_waiters.is_empty());
        if has_room {
            self.enqueue_data(target.mailbox_id, pid, bytes);
            self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
            return;
        }
        if timeout_us == 0 {
            self.finish_send_err(pid, req.dest_reg, req.result_ty, req.next_pc, SEND_ERR_FULL);
            return;
        }
        let waiter_id = self.next_waiter_id;
        self.next_waiter_id += 1;
        let deadline = self.driver.now_us().saturating_add(timeout_us as u64);
        let timer_id = self.schedule_timer(
            deadline,
            TimerEvent::SendWaitTimeout {
                pid,
                mailbox_id: target.mailbox_id,
                waiter_id,
                dest_reg: req.dest_reg,
                result_ty: req.result_ty,
                next_pc: req.next_pc,
            },
        );
        if let Some(slot) = self.mailboxes.get_mut(&target.mailbox_id) {
            slot.send_waiters.push_back(SendWaiter {
                waiter_id,
                sender_pid: pid,
                bytes,
                dest_reg: req.dest_reg,
                result_ty: req.result_ty,
                next_pc: req.next_pc,
                timer_id,
            });
        }
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.state = ProcState::Waiting(WaitState::SendWait {
                mailbox_id: target.mailbox_id,
                waiter_id,
                timer_id,
            });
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
        if mbox.scheduler_id != self.scheduler_id
            || mbox.owner_pid != pid
            || !self.mailboxes.contains_key(&mailbox_id)
        {
            self.finish_recv_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                RECV_ERR_CLOSED,
            );
            return;
        }
        if self.has_ready_entry(mailbox_id, want_signals) {
            if self.complete_pending_receive(
                pid,
                mailbox_id,
                want_signals,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
            ) {
                self.ready_queue.push_back(pid);
            }
            return;
        }
        if timeout_us == 0 {
            self.finish_recv_err(
                pid,
                req.dest_reg,
                req.result_ty,
                req.next_pc,
                RECV_ERR_TIMED_OUT,
            );
            return;
        }
        let deadline = self.driver.now_us().saturating_add(timeout_us as u64);
        let timer_id = self.schedule_timer(
            deadline,
            TimerEvent::ReceiveTimeout {
                pid,
                mailbox_id,
                dest_reg: req.dest_reg,
                result_ty: req.result_ty,
                next_pc: req.next_pc,
            },
        );
        if let Some(slot) = self.mailboxes.get_mut(&mailbox_id) {
            slot.recv_waiter = Some(RecvWaiter {
                want_signals,
                dest_reg: req.dest_reg,
                result_ty: req.result_ty,
                next_pc: req.next_pc,
                timer_id,
            });
        }
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.state = ProcState::Waiting(WaitState::Receive {
                mailbox_id,
                timer_id,
            });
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
        if mbox.scheduler_id != self.scheduler_id
            || mbox.owner_pid != pid
            || !self.mailboxes.contains_key(&mailbox_id)
        {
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
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.trap_exits_mailboxes.retain(|&id| id != mailbox_id);
            if enabled {
                proc.trap_exits_mailboxes.push(mailbox_id);
            }
        }
        self.finish_ok_unit(pid, req.dest_reg, req.result_ty, req.next_pc);
    }

    fn op_mailbox_len(&mut self, pid: u64, req: ProcessOpRequest) {
        let len = req.args[0]
            .as_capability()
            .inner
            .downcast_ref::<MailboxHandle>()
            .filter(|m| m.scheduler_id == self.scheduler_id && m.owner_pid == pid)
            .and_then(|m| self.mailboxes.get(&m.mailbox_id))
            .map_or(0, |slot| slot.data_count as i64);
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

    pub(super) fn finish_op_ok(&mut self, pid: u64, dest_reg: u32, next_pc: u32, val: Value) {
        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        let file = self
            .code_server
            .get(proc_gen)
            .map_or_else(|| self.code_server.current().file(), |g| g.file());
        if let Some(proc) = self.procs.get_mut(&pid) {
            complete_host_op(file, proc, dest_reg, next_pc, val);
            self.ready_queue.push_back(pid);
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

    fn finish_unit_enum_err(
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
                let file = self
                    .code_server
                    .get(proc_gen)
                    .map_or_else(|| self.code_server.current().file(), |g| g.file());
                if let Some(proc) = self.procs.get_mut(&pid) {
                    complete_host_op(file, proc, dest_reg, next_pc, val);
                    if push_ready {
                        self.ready_queue.push_back(pid);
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

    fn op_code_upgraded(&mut self, pid: u64, req: ProcessOpRequest) {
        let _ = self.bind_processes_cap(&req.args[0]);
        let cur_gen = self.code_server.current_id();
        let upgraded = self
            .procs
            .get(&pid)
            .is_some_and(|p| p.generation != cur_gen || p.code_swap_pending);
        self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Bool(upgraded));
    }

    fn op_process_swap(&mut self, pid: u64, req: ProcessOpRequest) {
        let Some((old_gen, proc_limits)) = self.procs.get(&pid).map(|p| (p.generation, p.limits))
        else {
            return;
        };
        let cur_gen = self.code_server.current_id();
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
            || !self.mailboxes.contains_key(&primary_mailbox_id)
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
        let Some(old_slot) = self.code_server.get(old_gen) else {
            self.fail_internal(pid, "missing old code generation during swap");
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

        let new_heap = Heap::new_with_hash_key(proc_limits.heap_size, self.root_hash_key);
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

        for rm in &retained_mailboxes {
            let Some(slot) = self.mailboxes.get(&rm.mailbox_id) else {
                self.finish_swap_err(
                    pid,
                    req.dest_reg,
                    req.result_ty,
                    req.next_pc,
                    SWAP_ERR_NOT_OWNER,
                );
                return;
            };
            let schema_buf;
            let schema: &[u8] = if rm.mailbox_id == primary_mailbox_id {
                &primary_schema
            } else {
                schema_buf = match verify_message_schema_equal(
                    &old_file.types,
                    rm.old_msg_ty,
                    &cur_file.types,
                    rm.cur_msg_ty,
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
                &schema_buf
            };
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

        if let Some(ref cell) = cur_slot.image().trace {
            let mut tr = cell.borrow_mut();
            if let Some(ref mut entered) = tr.entered
                && let Some(slot) = entered.get_mut(new_fn_idx as usize)
            {
                *slot = true;
            }
        }

        let new_stack = VmStack::with_initial_frame(
            cur_file,
            new_fn_idx,
            vec![new_inbox, new_state],
            stack_bytes,
        );

        for rm in &retained_mailboxes {
            if let Some(slot) = self.mailboxes.get_mut(&rm.mailbox_id) {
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

        let old_stack_and_heap = if let Some(proc) = self.procs.get_mut(&pid) {
            proc.generation = cur_gen;
            proc.code_swap_pending = false;
            proc.state = ProcState::Runnable;
            proc.stack_bytes = stack_bytes;
            let prev_stack = std::mem::replace(&mut proc.stack, new_stack);
            let prev_heap = std::mem::replace(&mut proc.heap, ProcHeap::Owned(new_heap));
            Some((prev_stack, prev_heap))
        } else {
            None
        };
        drop(old_stack_and_heap);
        self.drain_dropped_mailboxes();

        if old_gen != cur_gen {
            self.release_old_process_slot();
        }
        if let SchedulerDriver::Simulated(sim) = &mut self.driver {
            sim.log(format!("swap_ok p{pid} entry={entry_name}"));
        }
        self.ready_queue.push_back(pid);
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
        if pid == self.active_main_pid {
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
        if pid == self.active_main_pid {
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
        if pid == self.active_main_pid {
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
