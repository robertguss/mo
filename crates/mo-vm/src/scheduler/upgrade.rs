use std::collections::{BTreeSet, VecDeque};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use mo_heap::Heap;

use crate::code_server::{CodeGeneration, SharedCodeGen};
use crate::upgrade_bridge::{DrainOutcome, UpgradeCommand};
use crate::{ControlledOutcome, Image};

use super::WorkerRuntime;
use super::driver::ExecDriver;
use super::types::{
    ExitReason, LocalProc, LocalProcState, LocalWait, PendingDrain, ProcHeap, ProcMeta, SignalKind,
    WorkerEvent,
};

impl WorkerRuntime<'_, '_, '_> {
    fn wake_old_http_accepts(&self) {
        let cur_id = self.code_server.current_id();
        let mut woke = false;
        for proc in self.procs.values() {
            if proc.generation != cur_id
                && let LocalProcState::Waiting(LocalWait::HttpAccept { upgrade_wake, .. }) =
                    &proc.state
            {
                upgrade_wake.store(true, std::sync::atomic::Ordering::Release);
                woke = true;
            }
        }
        if woke && let ExecDriver::Real { ref hub } = self.driver {
            hub.wake_io_reactor();
        }
    }

    pub(super) fn sync_code_server(&mut self) {
        let ExecDriver::Real { ref hub } = self.driver else {
            return;
        };
        let (has_old, shared_cur, shared_old) = {
            let st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
            (
                st.has_old_gen,
                st.shared_current_gen.clone(),
                st.shared_old_gen.clone(),
            )
        };
        if !has_old && self.code_server.has_old() {
            self.code_server.reclaim_old();
        }
        if self.worker_id == 0 {
            return;
        }
        let Some(cur_s) = shared_cur else {
            return;
        };
        let need_cur = self.code_server.current_id() != cur_s.id;
        let need_old = match (&shared_old, self.code_server.old()) {
            (Some(s), Some(local)) => s.id != local.id,
            (Some(_), None) | (None, Some(_)) => true,
            (None, None) => false,
        };
        if !need_cur && !need_old {
            return;
        }
        let init_limits = crate::Limits {
            heap_size: self
                .root_limits
                .heap_size
                .min(mo_def::limits::MO_LIMIT_UPGRADE_RESTART_HEAP as usize),
            ..self.root_limits
        };
        let init_budget = Some(mo_def::limits::MO_LIMIT_UPGRADE_RESTART_WORK);
        let new_cur = if need_cur {
            let Ok(img) = Image::init_worker(
                cur_s.file.clone(),
                Arc::clone(&cur_s.decoded),
                init_limits,
                init_budget,
            ) else {
                return;
            };
            CodeGeneration::from_shared(&cur_s, img)
        } else {
            self.code_server.current().clone_shallow()
        };
        let new_old = match shared_old {
            None => None,
            Some(old_s) => {
                if self.code_server.current_id() == old_s.id {
                    Some(self.code_server.current().clone_shallow())
                } else if let Some(local_old) = self.code_server.old()
                    && local_old.id == old_s.id
                {
                    Some(local_old.clone_shallow())
                } else {
                    Image::init_worker(
                        old_s.file.clone(),
                        Arc::clone(&old_s.decoded),
                        init_limits,
                        init_budget,
                    )
                    .ok()
                    .map(|img| CodeGeneration::from_shared(&old_s, img))
                }
            }
        };
        self.code_server.replace_slots(new_cur, new_old);
        if need_cur {
            self.wake_old_http_accepts();
        }
    }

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
                    let check_now = self.driver.with_coord(|st, _| {
                        if !st.has_old_gen {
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
                    });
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
                    let has_old = self.driver.read_coord(|st| st.has_old_gen);
                    if has_old {
                        let _ = reply.send(Err(
                            "old generation is still active; drain before activating".to_string(),
                        ));
                        continue;
                    }
                    let image = match code.init(self.root_limits, self.engine) {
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
                    let shared = match &self.driver {
                        ExecDriver::Real { hub } if hub.max_workers > 1 => {
                            Some(SharedCodeGen::from_generation(&new_gen))
                        }
                        _ => None,
                    };
                    self.code_server.reclaim_old();
                    self.code_server.promote(new_gen);
                    self.wake_old_http_accepts();

                    let active_workers = self.driver.active_workers();
                    let mut wakes = Vec::new();
                    let mut reclaim_self = false;
                    self.driver.with_coord(|st, mut sim| {
                        st.current_gen_id = new_gen_id;
                        st.has_old_gen = true;
                        let prev_shared = st.shared_current_gen.take();
                        st.shared_old_gen = prev_shared;
                        st.shared_current_gen = shared;
                        st.old_process_count = st.procs.len();
                        let mut mboxes_to_signal = Vec::new();
                        for meta in st.procs.values() {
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
                            st.terminate_process(
                                &mut wakes,
                                vpid,
                                vreason,
                                active_workers,
                                sim.as_deref_mut(),
                            );
                        }
                        for wid in 1..active_workers {
                            wakes.push((wid, WorkerEvent::SyncCodeServer));
                        }
                        if st.old_process_count == 0 {
                            st.has_old_gen = false;
                            st.shared_old_gen = None;
                            reclaim_self = true;
                            for wid in 1..active_workers {
                                wakes.push((wid, WorkerEvent::ReclaimOld));
                            }
                        }
                    });
                    if reclaim_self {
                        self.code_server.reclaim_old();
                    }
                    self.deliver_wakes(wakes);
                    let spawn_res = self.spawn_upgraded_main().map(|()| new_gen_id);
                    let _ = reply.send(spawn_res);
                }
            }
        }
    }

    pub(super) fn check_pending_drain(&mut self) {
        enum DrainAction {
            None,
            Drained(SyncSender<Result<DrainOutcome, Vec<u64>>>),
            Purged {
                reply: SyncSender<Result<DrainOutcome, Vec<u64>>>,
                count: usize,
            },
        }

        let active_workers = self.driver.active_workers();
        let mut wakes = Vec::new();
        let action = self.driver.with_coord(|st, mut sim| {
            let Some(ref drain) = st.pending_drain else {
                return DrainAction::None;
            };
            if st.old_process_count == 0 || !st.has_old_gen {
                st.has_old_gen = false;
                st.shared_old_gen = None;
                for wid in 0..active_workers {
                    wakes.push((wid, WorkerEvent::ReclaimOld));
                }
                match st.pending_drain.take() {
                    Some(drain) => DrainAction::Drained(drain.reply),
                    None => DrainAction::None,
                }
            } else if Instant::now() >= drain.deadline {
                let Some(drain) = st.pending_drain.take() else {
                    return DrainAction::None;
                };
                let pinned = st.pinned_old_pids();
                if !drain.force_purge {
                    let _ = drain.reply.send(Err(pinned));
                    DrainAction::None
                } else {
                    let count = pinned.len();
                    let active_main = st.active_main_pid;
                    for pid in pinned {
                        if pid != active_main && st.procs.contains_key(&pid) {
                            st.terminate_process(
                                &mut wakes,
                                pid,
                                ExitReason::CodePurged,
                                active_workers,
                                sim.as_deref_mut(),
                            );
                        }
                    }
                    if st.old_process_count == 0 && st.has_old_gen {
                        st.has_old_gen = false;
                        st.shared_old_gen = None;
                        for wid in 0..active_workers {
                            wakes.push((wid, WorkerEvent::ReclaimOld));
                        }
                    }
                    DrainAction::Purged {
                        reply: drain.reply,
                        count,
                    }
                }
            } else {
                DrainAction::None
            }
        });

        match action {
            DrainAction::None => {
                self.deliver_wakes(wakes);
            }
            DrainAction::Drained(reply) => {
                self.deliver_and_sync_workers(wakes, active_workers);
                let _ = reply.send(Ok(DrainOutcome::Drained));
            }
            DrainAction::Purged { reply, count } => {
                self.deliver_and_sync_workers(wakes, active_workers);
                let _ = reply.send(Ok(DrainOutcome::Purged { count }));
            }
        }
    }

    fn deliver_and_sync_workers(
        &mut self,
        mut wakes: Vec<(usize, WorkerEvent)>,
        active_workers: usize,
    ) {
        if active_workers <= 1 {
            self.deliver_wakes(wakes);
            return;
        }
        let epoch = match &self.driver {
            ExecDriver::Real { hub } => hub.purge_sync.begin(active_workers - 1),
            ExecDriver::Sim(_) => {
                self.deliver_wakes(wakes);
                return;
            }
        };
        for wid in 1..active_workers {
            wakes.push((wid, WorkerEvent::FlushAndAck { epoch }));
        }
        self.deliver_wakes(wakes);
        if let ExecDriver::Real { hub } = &self.driver {
            hub.purge_sync.wait(
                epoch,
                Duration::from_secs(5),
                &hub.live_remote_workers,
                &hub.shutdown,
            );
        }
    }

    fn spawn_upgraded_main(&mut self) -> Result<(), String> {
        self.sync_code_server();
        let cur_id = self.code_server.current_id();
        let cur = self.code_server.current();
        let Some(main_fn) = cur.main_fn else {
            return Err("new code generation has no main entry".to_string());
        };
        let new_heap = Heap::with_budget_and_hash_key(
            self.root_budget.child(self.root_limits.heap_size),
            self.root_hash_key,
        );
        let built = crate::build_main_entry_stack(
            cur.image(),
            main_fn,
            &cur.actors_by_name,
            &cur.external_actors,
            &new_heap,
            self.host,
            self.root_limits,
        );
        match built {
            Ok((stack, stack_bytes)) => {
                let new_pid = self.driver.with_coord(|st, _| {
                    let pid = st.next_pid;
                    st.next_pid += 1;
                    st.procs.insert(
                        pid,
                        ProcMeta::new(cur_id, Some(0), Vec::new(), BTreeSet::new(), None),
                    );
                    st.active_main_pid = pid;
                    pid
                });
                self.procs.insert(
                    new_pid,
                    LocalProc {
                        generation: cur_id,
                        heap: ProcHeap::Owned(new_heap),
                        limits: self.root_limits,
                        stack,
                        stack_bytes,
                        state: LocalProcState::Runnable,
                    },
                );
                self.active_main_pid = new_pid;
                self.scan_initial_caps();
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
}
