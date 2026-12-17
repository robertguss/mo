use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mo_def::HostOpId;
use mo_heap::{Heap, Value};
use mo_host::trace::TRACE_WAKE_TIMER;
use mo_host::{clock_advance_fake, clock_sleep_validate, finish_blocking_io};

use crate::{ControlledOutcome, Limits};

use super::driver::ExecDriver;
use super::types::{
    BlockingIoSuspend, ChildArg, ChildSeed, ClockSleepRequest, ExitReason, IoCompletion, LocalProc,
    LocalProcState, LocalWait, MetaWait, ProcHeap, RECV_ERR_CLOSED, RECV_ERR_TIMED_OUT,
    SEND_ERR_DEAD, SEND_ERR_FULL, SimCallSuspend, SimCompletion, SimFlightToken, SpawnJob,
    SpawnKind, TimerEvent, WorkerEvent,
};
use super::{WorkerRuntime, complete_host_op};

impl WorkerRuntime<'_, '_, '_> {
    pub(super) fn deliver_wakes(&mut self, wakes: Vec<(usize, WorkerEvent)>) {
        if wakes.is_empty() {
            return;
        }
        let mut local = Vec::new();
        let mut remote = Vec::new();
        for (wid, ev) in wakes {
            if wid == self.worker_id {
                local.push(ev);
            } else {
                remote.push((wid, ev));
            }
        }
        if !remote.is_empty()
            && let ExecDriver::Real { hub } = &self.driver
        {
            hub.deliver_remote_wakes(remote);
        }
        for ev in local {
            self.apply_worker_event(ev);
        }
    }

    pub(super) fn drain_inbox_events(&mut self) {
        let mut events = Vec::new();
        let has_events = if let ExecDriver::Real { ref hub } = self.driver {
            hub.wakes[self.worker_id].drain(&mut events);
            !events.is_empty()
        } else {
            false
        };
        if !has_events {
            return;
        }
        self.set_busy();
        let count = events.len();
        for ev in events {
            self.apply_worker_event(ev);
        }
        if let ExecDriver::Real { ref hub } = self.driver {
            hub.pending_events.fetch_sub(count, Ordering::AcqRel);
        }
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
                let matches = self.procs.get(&pid).is_some_and(|p| {
                    matches!(
                        p.state,
                        LocalProcState::Waiting(LocalWait::Receive { timer_id: tid })
                            if tid == timer_id
                    )
                });
                if !matches {
                    return;
                }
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
                let matches = self.procs.get(&pid).is_some_and(|p| {
                    matches!(
                        p.state,
                        LocalProcState::Waiting(LocalWait::Receive { timer_id: tid })
                            if tid == timer_id
                    )
                });
                if !matches {
                    return;
                }
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::Runnable;
                }
                self.finish_recv_err(pid, dest_reg, result_ty, next_pc, RECV_ERR_CLOSED);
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
                        LocalProcState::Waiting(LocalWait::SendWait {
                            waiter_id: wid,
                            timer_id: tid,
                        }) if wid == waiter_id && tid == timer_id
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
                    self.finish_send_err(pid, dest_reg, result_ty, next_pc, SEND_ERR_DEAD);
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
                    self.cancel_local_wait(pid, &mut dead.state);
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
            WorkerEvent::WorkExhausted => {
                if self.worker_id == 0 && self.root_outcome.is_none() {
                    let defect = self.build_proc_defect(
                        self.active_main_pid,
                        "out of work: instruction budget exhausted".to_string(),
                        None,
                        0,
                        None,
                    );
                    self.root_outcome = Some(ControlledOutcome::Stopped(defect));
                }
            }
            WorkerEvent::IoComplete(done) => {
                if let ExecDriver::Real { ref hub } = self.driver {
                    hub.total_in_flight_io.fetch_sub(1, Ordering::SeqCst);
                }
                self.apply_io_completion(done);
            }
            WorkerEvent::SimComplete(done) => {
                self.apply_sim_completion(done);
            }
            WorkerEvent::SyncCodeServer | WorkerEvent::ReclaimOld => {
                self.sync_code_server();
            }
            WorkerEvent::FlushAndAck { epoch } => {
                self.drain_dropped_mailboxes();
                if let ExecDriver::Real { ref hub } = self.driver {
                    hub.purge_sync.ack(epoch);
                }
            }
        }
    }

    pub(super) fn cancel_local_wait(&mut self, pid: u64, state: &mut LocalProcState) {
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
                if let ExecDriver::Real { ref hub } = self.driver {
                    hub.wake_io_reactor();
                }
            }
            LocalWait::HttpFake { timer_id, .. } => {
                self.cancel_timer(timer_id);
                self.fake_http_waiters.retain(|&p| p != pid);
            }
            LocalWait::SimCall {
                timer_id,
                cancel,
                flight,
                ..
            } => {
                cancel.store(true, Ordering::Release);
                self.cancel_timer(timer_id);
                flight.release();
            }
        }
    }

    pub(super) fn claim_and_materialize(&mut self, job: SpawnJob) {
        if self.code_server.get(job.generation).is_none() {
            self.sync_code_server();
        }
        let claimed = self.driver.with_coord(|st, _| {
            if let Some(meta) = st.procs.get_mut(&job.pid) {
                meta.owner_worker = Some(self.worker_id);
                Some(std::mem::take(&mut meta.pending_events))
            } else {
                None
            }
        });
        let Some(pending_events) = claimed else {
            return;
        };
        let child_limits = Limits {
            stack_size: self.root_limits.stack_size,
            call_depth: self.root_limits.call_depth,
            heap_size: job.child_heap_limit,
        };
        let child_heap = Heap::with_budget_and_hash_key(
            self.root_budget.child(job.child_heap_limit),
            self.root_hash_key,
        );
        let seed_lease = job.seed_lease;
        let init = match job.kind {
            SpawnKind::Process {
                mailbox_id,
                closed,
                seed,
            } => match seed {
                None => Err(ExitReason::OutOfMemory),
                Some(s) => self.init_child_stack(
                    job.generation,
                    ChildSeed::Send(s),
                    &child_heap,
                    child_limits,
                    ChildArg::Mailbox {
                        child_pid: job.pid,
                        mailbox_id,
                        closed,
                    },
                ),
            },
            SpawnKind::HttpExchange { accepted, seed } => match seed {
                None => Err(ExitReason::OutOfMemory),
                Some(s) => self.init_child_stack(
                    job.generation,
                    ChildSeed::Send(s),
                    &child_heap,
                    child_limits,
                    ChildArg::HttpExchange(accepted),
                ),
            },
        };
        drop(seed_lease);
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
                self.terminate_process(job.pid, reason);
            }
        }
    }

    pub(super) fn apply_io_completion(&mut self, completion: IoCompletion) {
        let Some(proc) = self.procs.get_mut(&completion.pid) else {
            return;
        };
        let is_http_accept = matches!(
            &proc.state,
            LocalProcState::Waiting(LocalWait::HttpAccept { io_id, .. })
                if *io_id == completion.io_id
        );
        if is_http_accept {
            let LocalProcState::Waiting(LocalWait::HttpAccept {
                budget,
                seed,
                child_heap_limit,
                dest_reg,
                result_ty,
                next_pc,
                arg_types,
                recorded_args,
                ..
            }) = std::mem::replace(&mut proc.state, LocalProcState::Runnable)
            else {
                return;
            };
            self.finish_real_http_accept(
                completion.pid,
                budget,
                seed,
                child_heap_limit,
                dest_reg,
                result_ty,
                next_pc,
                &arg_types,
                &recorded_args,
                completion.done,
            );
            return;
        }
        let matches_io = matches!(
            &proc.state,
            LocalProcState::Waiting(LocalWait::HostIo { io_id, .. }) if *io_id == completion.io_id
        );
        if !matches_io {
            return;
        }
        let LocalProcState::Waiting(LocalWait::HostIo {
            pending,
            dest_reg,
            next_pc,
            ..
        }) = std::mem::replace(&mut proc.state, LocalProcState::Runnable)
        else {
            return;
        };
        let proc_gen = proc.generation;
        let file = self.code_server.file_for(proc_gen);
        let res = finish_blocking_io(proc.heap.as_heap(), &file.types, *pending, completion.done);
        match res {
            Ok(val) => {
                complete_host_op(file, proc, dest_reg, next_pc, val);
                self.ready.push_back(completion.pid);
            }
            Err(err) => {
                self.handle_host_error(completion.pid, err);
            }
        }
    }

    pub(super) fn handle_blocking_io(&mut self, pid: u64, mut suspend: BlockingIoSuspend) {
        let Some(work) = suspend.pending.take_work() else {
            self.ready.push_back(pid);
            return;
        };
        let io_id = self.driver.next_io_id();
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.state = LocalProcState::Waiting(LocalWait::HostIo {
                io_id,
                pending: Box::new(suspend.pending),
                cancel: suspend.cancel,
                dest_reg: suspend.dest_reg,
                next_pc: suspend.next_pc,
            });
        }
        self.submit_io(pid, io_id, work);
    }

    pub(super) fn handle_sim_call(&mut self, pid: u64, suspend: SimCallSuspend) {
        let ExecDriver::Real { ref hub } = self.driver else {
            self.fail_internal(pid, "async actor call requires real scheduler");
            return;
        };
        let hub = Arc::clone(hub);
        let call_id = self.driver.next_io_id();
        let timeout_us = u64::try_from(hub.actor_call_timeout.as_micros()).unwrap_or(u64::MAX);
        let deadline = self.driver.now_us().saturating_add(timeout_us);
        let timer_id = self.schedule_timer(deadline, TimerEvent::SimCallTimeout { pid, call_id });
        let cancel = Arc::new(AtomicBool::new(false));
        let flight = SimFlightToken::acquire(&hub.total_in_flight_io);
        let SimCallSuspend {
            target,
            descriptor,
            tool,
            tool_name,
            encoded_args,
            dest_reg,
            result_ty,
            next_pc,
            record_boundary,
            arg_types,
            recorded_args,
        } = suspend;
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.state = LocalProcState::Waiting(LocalWait::SimCall {
                call_id,
                timer_id,
                cancel: Arc::clone(&cancel),
                flight: Arc::clone(&flight),
                descriptor,
                tool,
                tool_name: tool_name.clone(),
                dest_reg,
                result_ty,
                next_pc,
                record_boundary,
                arg_types,
                recorded_args,
            });
        } else {
            cancel.store(true, Ordering::Release);
            self.cancel_timer(timer_id);
            flight.release();
            return;
        }
        hub.submit_sim_call(
            self.worker_id,
            pid,
            call_id,
            cancel,
            flight,
            target,
            tool,
            &tool_name,
            encoded_args,
        );
    }

    pub(super) fn apply_sim_completion(&mut self, completion: SimCompletion) {
        let matches_call = self.procs.get(&completion.pid).is_some_and(|p| {
            matches!(
                &p.state,
                LocalProcState::Waiting(LocalWait::SimCall { call_id, .. })
                    if *call_id == completion.call_id
            )
        });
        if !matches_call {
            return;
        }
        let Some(proc) = self.procs.get_mut(&completion.pid) else {
            return;
        };
        let LocalProcState::Waiting(LocalWait::SimCall {
            timer_id,
            flight,
            descriptor,
            tool,
            tool_name,
            dest_reg,
            result_ty,
            next_pc,
            record_boundary,
            arg_types,
            recorded_args,
            ..
        }) = std::mem::replace(&mut proc.state, LocalProcState::Runnable)
        else {
            return;
        };
        let proc_gen = proc.generation;
        self.cancel_timer(timer_id);
        flight.release();
        let file = self.code_server.file_for(proc_gen);
        let Some(proc) = self.procs.get_mut(&completion.pid) else {
            return;
        };
        let res = crate::actor_bridge::decode_remote_actor_reply(
            file,
            proc.heap.as_heap(),
            descriptor,
            tool,
            result_ty,
            completion.reply,
        );
        if record_boundary && let Some(recorder) = self.host.trace_recorder() {
            let (status, reply) = match &res {
                Ok(v) => (0u8, Some(v)),
                Err(_) => (1u8, None),
            };
            recorder.record_actor_call(
                &file.types,
                descriptor,
                tool,
                tool_name,
                &arg_types,
                &recorded_args,
                status,
                result_ty,
                reply,
            );
        }
        match res {
            Ok(val) => {
                complete_host_op(file, proc, dest_reg, next_pc, val);
                self.ready.push_back(completion.pid);
            }
            Err(report) => {
                self.fail_bug(completion.pid, &report);
            }
        }
    }

    pub(super) fn handle_clock_sleep(&mut self, pid: u64, req: ClockSleepRequest) {
        let Some(proc_gen) = self.procs.get(&pid).map(|p| p.generation) else {
            return;
        };
        if let Some(player) = self.host.trace_player() {
            let res = {
                let Some(proc) = self.procs.get(&pid) else {
                    return;
                };
                player.replay_host_call(
                    proc.heap.as_heap(),
                    &self.file_for_gen(proc_gen).types,
                    HostOpId::ClockSleep,
                    req.result_ty,
                )
            };
            if let Err(err) = res {
                self.handle_host_error(pid, err);
                return;
            }
            if !self.trace_scheduling || req.duration_us == 0 {
                let _ = clock_advance_fake(&req.clock_val, req.duration_us);
                self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
                return;
            }
            let deadline = self.driver.now_us().saturating_add(req.duration_us as u64);
            let timer_id = self.schedule_timer(
                deadline,
                TimerEvent::SleepWake {
                    pid,
                    dest_reg: req.dest_reg,
                    next_pc: req.next_pc,
                },
            );
            if let Some(proc) = self.procs.get_mut(&pid) {
                proc.state = LocalProcState::Waiting(LocalWait::Sleep { timer_id });
            }
            return;
        }

        let validated = clock_sleep_validate(&req.clock_val, req.duration_us);
        if let Some(recorder) = self.host.trace_recorder() {
            let rec_res = validated
                .as_ref()
                .map(|_| Value::Unit)
                .map_err(clone_host_error);
            recorder.record_host_op(
                &self.file_for_gen(proc_gen).types,
                HostOpId::ClockSleep,
                req.result_ty,
                &req.arg_types,
                &[req.clock_val.clone(), Value::Duration(req.duration_us)],
                &rec_res,
            );
        }
        let is_fake = match validated {
            Ok(kind) => kind == mo_host::ClockSleepKind::Fake,
            Err(err) => {
                self.handle_host_error(pid, err);
                return;
            }
        };
        if is_fake {
            self.host.register_fake_clock(&req.clock_val);
        }
        if req.duration_us == 0 {
            self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
            return;
        }
        if is_fake && !self.driver.is_simulated() {
            if let Err(err) = clock_advance_fake(&req.clock_val, req.duration_us) {
                self.handle_host_error(pid, err);
                return;
            }
            self.finish_op_ok(pid, req.dest_reg, req.next_pc, Value::Unit);
            return;
        }
        let deadline = self.driver.now_us().saturating_add(req.duration_us as u64);
        let timer_id = self.schedule_timer(
            deadline,
            TimerEvent::SleepWake {
                pid,
                dest_reg: req.dest_reg,
                next_pc: req.next_pc,
            },
        );
        if let Some(proc) = self.procs.get_mut(&pid) {
            proc.state = LocalProcState::Waiting(LocalWait::Sleep { timer_id });
        }
    }

    pub(super) fn schedule_timer(&mut self, deadline_us: u64, event: TimerEvent) -> u64 {
        let timer_id = self.driver.next_timer_id();
        self.insert_reserved_timer(deadline_us, timer_id, event);
        timer_id
    }

    pub(super) fn insert_reserved_timer(
        &mut self,
        deadline_us: u64,
        timer_id: u64,
        event: TimerEvent,
    ) {
        self.timers.insert((deadline_us, timer_id), event);
        self.timer_deadlines.insert(timer_id, deadline_us);
    }

    pub(super) fn cancel_timer(&mut self, timer_id: u64) {
        if let Some(deadline) = self.timer_deadlines.remove(&timer_id)
            && self.timers.remove(&(deadline, timer_id)).is_some()
        {
            self.driver.dec_timer_count();
        }
    }

    pub(super) fn fire_due_timers(&mut self) {
        let now = self.driver.now_us();
        loop {
            let due: Vec<(u64, u64)> = self
                .timers
                .keys()
                .take_while(|&&(deadline, _)| deadline <= now)
                .copied()
                .collect();
            if due.is_empty() {
                break;
            }
            let key = if due.len() > 1
                && let ExecDriver::Sim(state) = &mut self.driver
                && state.sim.config.enable_timer_storms
            {
                let sim = &mut state.sim;
                let idx = sim.pick_index(due.len());
                if idx != 0 {
                    let chosen = due[idx];
                    if sim
                        .try_inject_fault(|| format!("timer_storm(t{})", chosen.1))
                        .is_some()
                    {
                        sim.log(format!("timer_storm t{}", chosen.1));
                        chosen
                    } else {
                        due[0]
                    }
                } else {
                    due[0]
                }
            } else {
                due[0]
            };
            let (_, timer_id) = key;
            self.timer_deadlines.remove(&timer_id);
            let Some(event) = self.timers.remove(&key) else {
                continue;
            };
            self.driver.dec_timer_count();
            if self.worker_id == 0
                && self.trace_scheduling
                && let Some(recorder) = self.host.trace_recorder()
            {
                recorder.record_process_wake(TRACE_WAKE_TIMER, timer_id);
            }
            self.fire_timer_event(timer_id, event);
        }
    }

    pub(super) fn fire_timer_event(&mut self, timer_id: u64, event: TimerEvent) {
        match event {
            TimerEvent::ReceiveTimeout {
                pid,
                mailbox_id,
                dest_reg,
                result_ty,
                next_pc,
            } => {
                let claimed = self.driver.with_coord(|st, _| {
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
                });
                if claimed {
                    if let Some(proc) = self.procs.get_mut(&pid) {
                        proc.state = LocalProcState::Runnable;
                    }
                    self.finish_recv_err(pid, dest_reg, result_ty, next_pc, RECV_ERR_TIMED_OUT);
                }
            }
            TimerEvent::SendWaitTimeout {
                pid,
                mailbox_id,
                waiter_id,
                dest_reg,
                result_ty,
                next_pc,
            } => {
                let claimed = self.driver.with_coord(|st, _| {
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
                });
                if claimed {
                    if let Some(proc) = self.procs.get_mut(&pid) {
                        proc.state = LocalProcState::Runnable;
                    }
                    self.finish_send_err(pid, dest_reg, result_ty, next_pc, SEND_ERR_FULL);
                }
            }
            TimerEvent::SleepWake {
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
            TimerEvent::StopEscalation { target_pid } => {
                let exists = self
                    .driver
                    .read_coord(|st| st.procs.contains_key(&target_pid));
                if exists {
                    self.terminate_process(target_pid, ExitReason::Killed);
                }
            }
            TimerEvent::HttpWaitTimeout {
                pid,
                waiter_id,
                dest_reg,
                result_ty,
                next_pc,
            } => {
                let still_waiting = self.procs.get(&pid).is_some_and(|p| {
                    matches!(
                        p.state,
                        LocalProcState::Waiting(LocalWait::HttpFake {
                            waiter_id: wid,
                            timer_id: tid,
                            ..
                        }) if wid == waiter_id && tid == timer_id
                    )
                });
                if !still_waiting {
                    return;
                }
                self.fake_http_waiters.retain(|&p| p != pid);
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::Runnable;
                }
                self.finish_http_err(
                    pid,
                    dest_reg,
                    result_ty,
                    next_pc,
                    &mo_host::http_server::HttpServerErr::TimedOut,
                );
            }
            TimerEvent::HttpCapacityBackoff {
                pid,
                dest_reg,
                result_ty,
                next_pc,
                arg_types,
                recorded_args,
            } => {
                let still_waiting = self.procs.get(&pid).is_some_and(|p| {
                    matches!(
                        p.state,
                        LocalProcState::Waiting(LocalWait::HttpBackoff { timer_id: tid })
                            if tid == timer_id
                    )
                });
                if !still_waiting {
                    return;
                }
                if let Some(proc) = self.procs.get_mut(&pid) {
                    proc.state = LocalProcState::Runnable;
                }
                self.finish_http_err_recorded(
                    pid,
                    dest_reg,
                    result_ty,
                    next_pc,
                    &mo_host::http_server::HttpServerErr::TooManyConnections,
                    Some((&arg_types, &recorded_args)),
                );
            }
            TimerEvent::SimCallTimeout { pid, call_id } => {
                let still_waiting = self.procs.get(&pid).is_some_and(|p| {
                    matches!(
                        p.state,
                        LocalProcState::Waiting(LocalWait::SimCall {
                            call_id: cid,
                            timer_id: tid,
                            ..
                        }) if cid == call_id && tid == timer_id
                    )
                });
                if !still_waiting {
                    return;
                }
                if let Some(proc) = self.procs.get_mut(&pid)
                    && let LocalProcState::Waiting(LocalWait::SimCall { cancel, flight, .. }) =
                        std::mem::replace(&mut proc.state, LocalProcState::Runnable)
                {
                    cancel.store(true, Ordering::Release);
                    flight.release();
                }
                self.fail_bug(pid, "actor call timed out");
            }
        }
    }
}

fn clone_host_error(err: &mo_host::HostError) -> mo_host::HostError {
    match err {
        mo_host::HostError::Bug { reason, detail } => mo_host::HostError::Bug {
            reason,
            detail: detail.clone(),
        },
        mo_host::HostError::Internal { reason } => mo_host::HostError::Internal { reason },
        mo_host::HostError::OutOfMemory { value_bytes_limit } => mo_host::HostError::OutOfMemory {
            value_bytes_limit: *value_bytes_limit,
        },
        mo_host::HostError::UnimplementedCapability(cap) => {
            mo_host::HostError::UnimplementedCapability(*cap)
        }
    }
}
