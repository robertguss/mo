use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;

use mo_def::limits::{
    MO_LIMIT_PROCESS_MAILBOX_SIGNALS, MO_LIMIT_PROCESS_MAX_CHILDREN, MO_LIMIT_PROCESS_MAX_MAILBOXES,
};

use crate::ControlledOutcome;

use super::WorkerRuntime;
use super::coord::CoordState;
use super::driver::ExecDriver;
use super::types::{
    LocalProc, LocalProcState, LocalWait, MailboxEntry, MailboxSlot, MetaWait, ProcMeta,
    SignalKind, TimerEvent,
};

pub(super) type TimerSnapshot<'t> = (&'t BTreeMap<(u64, u64), TimerEvent>, &'t HashMap<u64, u64>);

pub(super) fn check_coord_invariants(
    coord: &CoordState,
    code_server_has_old: bool,
    local_timers: Option<TimerSnapshot<'_>>,
    local_procs: Option<&HashMap<u64, LocalProc<'_>>>,
) -> Result<(), String> {
    if coord.mailboxes.len() > MO_LIMIT_PROCESS_MAX_MAILBOXES as usize {
        return Err(format!(
            "mailbox count {} exceeded limit",
            coord.mailboxes.len()
        ));
    }
    if coord.live_children > MO_LIMIT_PROCESS_MAX_CHILDREN as usize {
        return Err(format!(
            "live_children {} exceeded limit",
            coord.live_children
        ));
    }
    let actual_children = coord.procs.values().filter(|p| p.budget.is_some()).count();
    if actual_children != coord.live_children {
        return Err(format!(
            "live_children mismatch: tracked={}, actual={actual_children}",
            coord.live_children
        ));
    }
    let actual_old = coord
        .procs
        .values()
        .filter(|p| p.generation != coord.current_gen_id)
        .count();
    if actual_old != coord.old_process_count {
        return Err(format!(
            "old_process_count mismatch: tracked={}, actual={actual_old}",
            coord.old_process_count
        ));
    }
    if coord.old_process_count == 0 && code_server_has_old {
        return Err("code_server retained old generation with zero old processes".to_string());
    }
    if coord.old_process_count > 0 && !code_server_has_old {
        return Err("code_server missing old generation with live old processes".to_string());
    }
    let timer_deadlines = if let Some((timers, deadlines)) = local_timers {
        if timers.len() != deadlines.len() {
            return Err(format!(
                "timer table mismatch: timers={}, deadlines={}",
                timers.len(),
                deadlines.len()
            ));
        }
        Some(deadlines)
    } else {
        None
    };

    let mut mbox_ids: Vec<u64> = coord.mailboxes.keys().copied().collect();
    mbox_ids.sort_unstable();
    let mut charged_coord_bytes = 0usize;
    for mbox_id in mbox_ids {
        let slot = &coord.mailboxes[&mbox_id];
        check_mailbox_invariant(coord, mbox_id, slot, timer_deadlines)?;
        for entry in &slot.queue {
            match entry {
                MailboxEntry::Data { bytes, .. } => {
                    charged_coord_bytes = charged_coord_bytes.saturating_add(bytes.len());
                }
                MailboxEntry::Signal(
                    SignalKind::Down { reason, .. } | SignalKind::Exit { reason, .. },
                ) => {
                    charged_coord_bytes =
                        charged_coord_bytes.saturating_add(reason.charged_bytes());
                }
                MailboxEntry::Signal(SignalKind::CodeSwap) => {}
            }
        }
        for waiter in &slot.send_waiters {
            charged_coord_bytes = charged_coord_bytes.saturating_add(waiter.bytes.len());
        }
    }
    for reason in coord.last_exit_reasons.values() {
        charged_coord_bytes = charged_coord_bytes.saturating_add(reason.charged_bytes());
    }
    let root_used = coord.root_budget.used();
    let root_limit = coord.root_budget.limit();
    if charged_coord_bytes > root_used {
        return Err(format!(
            "coord charged bytes {charged_coord_bytes} exceeded root_budget.used() {root_used}"
        ));
    }
    if root_used > root_limit {
        return Err(format!(
            "root_budget.used() {root_used} exceeded root_budget.limit() {root_limit}"
        ));
    }

    let mut mon_ids: Vec<u64> = coord.monitors.keys().copied().collect();
    mon_ids.sort_unstable();
    for mon_id in mon_ids {
        let entry = &coord.monitors[&mon_id];
        if !coord
            .procs
            .get(&entry.watcher_pid)
            .is_some_and(|p| p.outgoing_monitors.contains(&mon_id))
        {
            return Err(format!(
                "monitor {mon_id} missing from watcher p{}",
                entry.watcher_pid
            ));
        }
        if !coord
            .procs
            .get(&entry.target_pid)
            .is_some_and(|p| p.incoming_monitors.contains(&mon_id))
        {
            return Err(format!(
                "monitor {mon_id} missing from target p{}",
                entry.target_pid
            ));
        }
        if !coord
            .mailboxes
            .get(&entry.dest_mailbox_id)
            .is_some_and(|m| m.attached_monitors.contains(&mon_id))
        {
            return Err(format!(
                "monitor {mon_id} missing from mailbox {}",
                entry.dest_mailbox_id
            ));
        }
    }

    let mut pids: Vec<u64> = coord.procs.keys().copied().collect();
    pids.sort_unstable();
    for pid in pids {
        let local = local_procs.and_then(|map| map.get(&pid));
        check_proc_invariant(coord, pid, &coord.procs[&pid], local, timer_deadlines)?;
    }
    Ok(())
}

fn check_mailbox_invariant(
    coord: &CoordState,
    mbox_id: u64,
    slot: &MailboxSlot,
    timer_deadlines: Option<&HashMap<u64, u64>>,
) -> Result<(), String> {
    let mut actual_data = 0usize;
    let mut actual_signals = 0usize;
    for entry in &slot.queue {
        match entry {
            MailboxEntry::Data { .. } => actual_data += 1,
            MailboxEntry::Signal(_) => actual_signals += 1,
        }
    }
    if actual_data != slot.data_count {
        return Err(format!(
            "mailbox {mbox_id} data_count mismatch: tracked={}, actual={actual_data}",
            slot.data_count
        ));
    }
    if actual_signals != slot.signal_count {
        return Err(format!(
            "mailbox {mbox_id} signal_count mismatch: tracked={}, actual={actual_signals}",
            slot.signal_count
        ));
    }
    if slot.signal_count > MO_LIMIT_PROCESS_MAILBOX_SIGNALS as usize {
        return Err(format!(
            "mailbox {mbox_id} signal_count {} exceeded limit",
            slot.signal_count
        ));
    }
    if slot.data_count > slot.capacity {
        return Err(format!(
            "mailbox {mbox_id} overflow: data_count={} > capacity={}",
            slot.data_count, slot.capacity
        ));
    }
    if !slot.send_waiters.is_empty() && slot.data_count < slot.capacity {
        return Err(format!(
            "mailbox {mbox_id} lost wakeup: {} send_waiters parked while data_count={} < capacity={}",
            slot.send_waiters.len(),
            slot.data_count,
            slot.capacity
        ));
    }
    if slot.closed.load(Ordering::Acquire) {
        return Err(format!("live mailbox {mbox_id} marked closed"));
    }
    let Some(owner) = coord.procs.get(&slot.owner_pid) else {
        return Err(format!(
            "mailbox {mbox_id} owner p{} missing",
            slot.owner_pid
        ));
    };
    if let Some(ref waiter) = slot.recv_waiter {
        let ok = matches!(
            owner.wait,
            MetaWait::Receive {
                mailbox_id,
                timer_id,
            } if mailbox_id == mbox_id && timer_id == waiter.timer_id
        );
        let timer_ok = timer_deadlines.is_none_or(|d| d.contains_key(&waiter.timer_id));
        if !ok || !timer_ok {
            return Err(format!(
                "mailbox {mbox_id} recv_waiter inconsistent with owner p{} state",
                slot.owner_pid
            ));
        }
    }
    for waiter in &slot.send_waiters {
        let ok = coord.procs.get(&waiter.sender_pid).is_some_and(|p| {
            matches!(
                p.wait,
                MetaWait::SendWait {
                    mailbox_id,
                    waiter_id,
                    timer_id,
                } if mailbox_id == mbox_id
                    && waiter_id == waiter.waiter_id
                    && timer_id == waiter.timer_id
            )
        });
        let timer_ok = timer_deadlines.is_none_or(|d| d.contains_key(&waiter.timer_id));
        if !ok || !timer_ok {
            return Err(format!(
                "mailbox {mbox_id} send_waiter {} inconsistent with sender p{}",
                waiter.waiter_id, waiter.sender_pid
            ));
        }
    }
    for &mon_id in &slot.attached_monitors {
        if !coord
            .monitors
            .get(&mon_id)
            .is_some_and(|m| m.dest_mailbox_id == mbox_id)
        {
            return Err(format!(
                "mailbox {mbox_id} references missing/mismatched monitor {mon_id}"
            ));
        }
    }
    Ok(())
}

fn check_proc_invariant(
    coord: &CoordState,
    pid: u64,
    proc: &ProcMeta,
    local: Option<&LocalProc<'_>>,
    timer_deadlines: Option<&HashMap<u64, u64>>,
) -> Result<(), String> {
    for &other in &proc.links {
        if !coord
            .procs
            .get(&other)
            .is_some_and(|p| p.links.contains(&pid))
        {
            return Err(format!("asymmetric link p{pid} -> p{other}"));
        }
    }
    for &mon_id in &proc.outgoing_monitors {
        if !coord
            .monitors
            .get(&mon_id)
            .is_some_and(|m| m.watcher_pid == pid)
        {
            return Err(format!("stale outgoing monitor {mon_id} on p{pid}"));
        }
    }
    for &mon_id in &proc.incoming_monitors {
        if !coord
            .monitors
            .get(&mon_id)
            .is_some_and(|m| m.target_pid == pid)
        {
            return Err(format!("stale incoming monitor {mon_id} on p{pid}"));
        }
    }
    for &mbox_id in &proc.owned_mailboxes {
        if !coord
            .mailboxes
            .get(&mbox_id)
            .is_some_and(|m| m.owner_pid == pid)
        {
            return Err(format!("stale owned mailbox {mbox_id} on p{pid}"));
        }
    }
    for sw in &proc.stop_waiters {
        let ok = coord.procs.get(&sw.caller_pid).is_some_and(|caller| {
            matches!(
                caller.wait,
                MetaWait::Stopping {
                    target_pid,
                    timer_id,
                } if target_pid == pid && timer_id == sw.timer_id
            )
        });
        let timer_ok = timer_deadlines.is_none_or(|d| d.contains_key(&sw.timer_id));
        if !ok || !timer_ok {
            return Err(format!(
                "stop_waiter on p{pid} inconsistent with caller p{}",
                sw.caller_pid
            ));
        }
    }
    match proc.wait {
        MetaWait::None => {}
        MetaWait::Receive {
            mailbox_id,
            timer_id,
        } => {
            let ok = coord.mailboxes.get(&mailbox_id).is_some_and(|m| {
                m.owner_pid == pid
                    && m.recv_waiter
                        .as_ref()
                        .is_some_and(|w| w.timer_id == timer_id)
            });
            if !ok {
                return Err(format!(
                    "p{pid} waiting on receive m{mailbox_id} without matching recv_waiter"
                ));
            }
        }
        MetaWait::SendWait {
            mailbox_id,
            waiter_id,
            timer_id,
        } => {
            let ok = coord.mailboxes.get(&mailbox_id).is_some_and(|m| {
                m.send_waiters.iter().any(|w| {
                    w.sender_pid == pid && w.waiter_id == waiter_id && w.timer_id == timer_id
                })
            });
            if !ok {
                return Err(format!(
                    "p{pid} waiting on send_wait m{mailbox_id} without matching send_waiter"
                ));
            }
        }
        MetaWait::Stopping {
            target_pid,
            timer_id,
        } => {
            let ok = coord.procs.get(&target_pid).is_some_and(|t| {
                t.stop_waiters
                    .iter()
                    .any(|w| w.caller_pid == pid && w.timer_id == timer_id)
            });
            if !ok {
                return Err(format!(
                    "p{pid} stopping p{target_pid} without matching stop_waiter"
                ));
            }
        }
    }
    if let Some(lp) = local
        && let Some(deadlines) = timer_deadlines
        && let LocalProcState::Waiting(ref wait) = lp.state
    {
        match wait {
            LocalWait::Sleep { timer_id } | LocalWait::HttpBackoff { timer_id } => {
                if !deadlines.contains_key(timer_id) {
                    return Err(format!("p{pid} sleeping on missing timer {timer_id}"));
                }
            }
            LocalWait::HttpFake { timer_id, .. } => {
                if !deadlines.contains_key(timer_id) {
                    return Err(format!(
                        "p{pid} waiting on fake http op with missing timer {timer_id}"
                    ));
                }
            }
            LocalWait::Receive { timer_id } => {
                if !matches!(proc.wait, MetaWait::Receive { timer_id: id, .. } if id == *timer_id)
                    || !deadlines.contains_key(timer_id)
                {
                    return Err(format!(
                        "p{pid} local receive wait inconsistent with coord wait or timer {timer_id}"
                    ));
                }
            }
            LocalWait::SendWait {
                waiter_id,
                timer_id,
            } => {
                if !matches!(
                    proc.wait,
                    MetaWait::SendWait {
                        waiter_id: wid,
                        timer_id: tid,
                        ..
                    } if wid == *waiter_id && tid == *timer_id
                ) || !deadlines.contains_key(timer_id)
                {
                    return Err(format!(
                        "p{pid} local send_wait inconsistent with coord wait or timer {timer_id}"
                    ));
                }
            }
            LocalWait::Stopping { timer_id } => {
                if !matches!(proc.wait, MetaWait::Stopping { timer_id: id, .. } if id == *timer_id)
                    || !deadlines.contains_key(timer_id)
                {
                    return Err(format!(
                        "p{pid} local stopping wait inconsistent with coord wait or timer {timer_id}"
                    ));
                }
            }
            LocalWait::SimCall { timer_id, .. } => {
                if !deadlines.contains_key(timer_id) {
                    return Err(format!(
                        "p{pid} waiting on sim actor call with missing timer {timer_id}"
                    ));
                }
            }
            LocalWait::HostIo { .. } | LocalWait::HttpAccept { .. } => {}
        }
    }
    Ok(())
}

impl WorkerRuntime<'_, '_, '_> {
    pub(super) fn maybe_verify_invariants(&mut self) {
        let verify = matches!(
            &self.driver,
            ExecDriver::Sim(state) if state.sim.config.verify_invariants
        );
        if !verify || self.root_outcome.is_some() {
            return;
        }
        if let Err(msg) = self.check_invariants() {
            let defect = self.build_proc_defect(
                0,
                format!("internal error: scheduler invariant violated: {msg}"),
                None,
                0,
                None,
            );
            self.root_outcome = Some(ControlledOutcome::Stopped(defect));
        }
    }

    pub(super) fn check_invariants(&self) -> Result<(), String> {
        let has_old = self.code_server.has_old();
        let timers = (&self.timers, &self.timer_deadlines);
        let local_procs = &self.procs;
        self.driver.read_coord(|coord| {
            check_coord_invariants(coord, has_old, Some(timers), Some(local_procs))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use mo_bytecode::types::TypeTable;
    use mo_bytecode::{
        BYTECODE_FLAGS_NONE, BYTECODE_MAGIC, BYTECODE_MAJOR, BYTECODE_MINOR, BytecodeFile, Header,
    };
    use mo_heap::Heap;
    use mo_host::HostContext;

    use super::*;
    use crate::scheduler::sim::{SimConfig, SimDriver};
    use crate::scheduler::types::{
        MessageEncoding, MonitorEntry, ProcHeap, RecvWaiter, SendWaiter, SignalKind, StopWaiter,
    };
    use crate::{Image, Limits, VmStack};

    fn make_image() -> Image {
        let file = BytecodeFile {
            header: Header {
                magic: BYTECODE_MAGIC,
                major: BYTECODE_MAJOR,
                minor: BYTECODE_MINOR,
                flags: BYTECODE_FLAGS_NONE,
                checksum: 0,
            },
            program_checksum: 0,
            strings: Vec::new(),
            types: TypeTable::from_raw(Vec::new(), Vec::new()),
            constants: Vec::new(),
            globals: Vec::new(),
            init: Vec::new(),
            functions: Vec::new(),
            code_offsets: Vec::new(),
            modules: Vec::new(),
            files: Vec::new(),
            debug: Vec::new(),
            services: Vec::new(),
        };
        let verified = mo_bytecode::verify_file(&file).expect("verify empty file");
        Image::init(verified, Limits::default()).expect("empty image")
    }

    fn make_rt<'a>(
        image: &'a Image,
        heap: &'a Heap,
        host: &'a mut HostContext,
    ) -> WorkerRuntime<'a, 'a, 'a> {
        let mut procs = HashMap::new();
        procs.insert(
            0,
            LocalProc {
                generation: 1,
                heap: ProcHeap::Borrowed(heap),
                limits: Limits::default(),
                stack: VmStack {
                    frames: Vec::new(),
                    regs: Vec::new(),
                    states: Vec::new(),
                    scratch_args: Vec::new(),
                },
                stack_bytes: 0,
                state: LocalProcState::Runnable,
            },
        );
        let mut ready = VecDeque::new();
        ready.push_back(0);
        WorkerRuntime {
            worker_id: 0,
            scheduler_id: 1,
            engine: crate::Engine::Vm,
            code_server: crate::code_server::CodeServer::single(image),
            upgrade_rx: None,
            host,
            root_limits: Limits::default(),
            root_budget: heap.budget().clone(),
            root_hash_key: heap.hash_key(),
            keep_running: None,
            observer: None,
            driver: ExecDriver::new_sim(
                CoordState::new(1, 1, heap.budget().clone()),
                SimDriver::with_config(SimConfig::basic(1)),
                None,
            ),
            forced_sim: true,
            trace_scheduling: false,
            procs,
            active_main_pid: 0,
            ready,
            dropped_mailboxes: Rc::new(RefCell::new(Vec::new())),
            timers: BTreeMap::new(),
            timer_deadlines: HashMap::new(),
            fake_http_waiters: Vec::new(),
            root_outcome: None,
            rewind_target: None,
            rewind_captured: None,
            idle_marked: false,
        }
    }

    #[test]
    fn check_invariants_detects_every_corrupted_scheduler_state() {
        let image = make_image();
        let heap = Heap::new(1024 * 1024);
        let mut host = HostContext::stdio(Vec::new(), Vec::new());

        let mut rt = make_rt(&image, &heap, &mut host);
        assert!(rt.check_invariants().is_ok());

        rt.driver.with_coord(|c, _| c.live_children = 1);
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("live_children mismatch")
        );
        rt.driver
            .with_coord(|c, _| c.live_children = MO_LIMIT_PROCESS_MAX_CHILDREN as usize + 1);
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("exceeded limit")
        );
        rt.driver.with_coord(|c, _| c.live_children = 0);

        rt.driver.with_coord(|c, _| c.old_process_count = 1);
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("old_process_count mismatch")
        );
        rt.driver.with_coord(|c, _| c.old_process_count = 0);

        rt.timer_deadlines.insert(99, 100);
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("timer table mismatch")
        );
        rt.timer_deadlines.clear();

        let slot = MailboxSlot {
            owner_pid: 0,
            generation: 1,
            msg_ty: 0,
            capacity: 1,
            queue: VecDeque::new(),
            data_count: 1,
            signal_count: 0,
            closed: Arc::new(AtomicBool::new(false)),
            send_waiters: VecDeque::new(),
            recv_waiter: None,
            attached_monitors: BTreeSet::new(),
        };
        rt.driver.with_coord(|c, _| {
            c.mailboxes.insert(1, slot);
        });
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("data_count mismatch")
        );

        rt.driver.with_coord(|c, _| {
            let m = c.mailboxes.get_mut(&1).expect("m1");
            m.data_count = 0;
            m.signal_count = 1;
        });
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("signal_count mismatch")
        );

        rt.driver.with_coord(|c, _| {
            let budget = c.root_budget.clone();
            let m = c.mailboxes.get_mut(&1).expect("m1");
            m.signal_count = 0;
            m.queue.push_back(MailboxEntry::Data {
                sender: 0,
                bytes: MessageEncoding::SameGen(mo_heap::ChargedBytes::new(budget.clone())),
            });
            m.queue.push_back(MailboxEntry::Data {
                sender: 0,
                bytes: MessageEncoding::SameGen(mo_heap::ChargedBytes::new(budget)),
            });
            m.data_count = 2;
        });
        assert!(rt.check_invariants().unwrap_err().contains("overflow"));

        rt.driver.with_coord(|c, _| {
            let budget = c.root_budget.clone();
            let m = c.mailboxes.get_mut(&1).expect("m1");
            m.queue.clear();
            m.data_count = 0;
            m.send_waiters.push_back(SendWaiter {
                waiter_id: 1,
                sender_pid: 0,
                bytes: MessageEncoding::SameGen(mo_heap::ChargedBytes::new(budget)),
                dest_reg: 0,
                result_ty: 0,
                next_pc: 0,
                timer_id: 1,
            });
        });
        assert!(rt.check_invariants().unwrap_err().contains("lost wakeup"));

        rt.driver.with_coord(|c, _| {
            let m = c.mailboxes.get_mut(&1).expect("m1");
            m.send_waiters.clear();
            m.closed.store(true, Ordering::Release);
        });
        assert!(rt.check_invariants().unwrap_err().contains("marked closed"));

        rt.driver.with_coord(|c, _| {
            let m = c.mailboxes.get_mut(&1).expect("m1");
            m.closed.store(false, Ordering::Release);
            m.owner_pid = 999;
        });
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("owner p999 missing")
        );

        rt.driver.with_coord(|c, _| {
            let m = c.mailboxes.get_mut(&1).expect("m1");
            m.owner_pid = 0;
            m.recv_waiter = Some(RecvWaiter {
                want_signals: false,
                dest_reg: 0,
                result_ty: 0,
                next_pc: 0,
                timer_id: 5,
            });
        });
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("recv_waiter inconsistent")
        );

        rt.driver.with_coord(|c, _| {
            let m = c.mailboxes.get_mut(&1).expect("m1");
            m.recv_waiter = None;
            m.attached_monitors.insert(77);
        });
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("missing/mismatched monitor")
        );
        rt.driver.with_coord(|c, _| c.mailboxes.clear());

        rt.driver.with_coord(|c, _| {
            c.monitors.insert(
                77,
                MonitorEntry {
                    watcher_pid: 0,
                    dest_mailbox_id: 1,
                    target_pid: 0,
                },
            );
        });
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("missing from watcher")
        );
        rt.driver.with_coord(|c, _| {
            c.procs
                .get_mut(&0)
                .expect("p0")
                .outgoing_monitors
                .insert(77);
        });
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("missing from target")
        );
        rt.driver.with_coord(|c, _| {
            c.procs
                .get_mut(&0)
                .expect("p0")
                .incoming_monitors
                .insert(77);
        });
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("missing from mailbox")
        );
        rt.driver.with_coord(|c, _| c.monitors.clear());
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("stale outgoing monitor")
        );
        rt.driver.with_coord(|c, _| {
            c.procs.get_mut(&0).expect("p0").outgoing_monitors.clear();
        });
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("stale incoming monitor")
        );
        rt.driver.with_coord(|c, _| {
            c.procs.get_mut(&0).expect("p0").incoming_monitors.clear();
        });

        rt.driver.with_coord(|c, _| {
            c.procs.get_mut(&0).expect("p0").links.insert(42);
        });
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("asymmetric link")
        );
        rt.driver.with_coord(|c, _| {
            c.procs.get_mut(&0).expect("p0").links.clear();
        });

        rt.driver.with_coord(|c, _| {
            c.procs.get_mut(&0).expect("p0").owned_mailboxes.push(55);
        });
        assert!(
            rt.check_invariants()
                .unwrap_err()
                .contains("stale owned mailbox")
        );
        rt.driver.with_coord(|c, _| {
            c.procs.get_mut(&0).expect("p0").owned_mailboxes.clear();
        });

        rt.driver.with_coord(|c, _| {
            c.procs
                .get_mut(&0)
                .expect("p0")
                .stop_waiters
                .push(StopWaiter {
                    caller_pid: 0,
                    dest_reg: 0,
                    result_ty: 0,
                    next_pc: 0,
                    timer_id: 9,
                });
        });
        assert!(rt.check_invariants().unwrap_err().contains("stop_waiter"));
        rt.driver.with_coord(|c, _| {
            c.procs.get_mut(&0).expect("p0").stop_waiters.clear();
        });

        for bad_wait in [
            MetaWait::Receive {
                mailbox_id: 1,
                timer_id: 1,
            },
            MetaWait::SendWait {
                mailbox_id: 1,
                waiter_id: 1,
                timer_id: 1,
            },
            MetaWait::Stopping {
                target_pid: 0,
                timer_id: 1,
            },
        ] {
            rt.driver.with_coord(|c, _| {
                c.procs.get_mut(&0).expect("p0").wait = bad_wait;
            });
            assert!(rt.check_invariants().is_err());
        }
        rt.driver.with_coord(|c, _| {
            c.procs.get_mut(&0).expect("p0").wait = MetaWait::None;
        });

        rt.procs.get_mut(&0).expect("p0").state =
            LocalProcState::Waiting(LocalWait::Sleep { timer_id: 1 });
        assert!(rt.check_invariants().is_err());

        let _ = SignalKind::CodeSwap;
    }

    #[test]
    fn stale_wake_receive_and_receive_closed_events_are_ignored() {
        let image = make_image();
        let heap = Heap::new(1024 * 1024);
        let mut host = HostContext::stdio(Vec::new(), Vec::new());
        let mut rt = make_rt(&image, &heap, &mut host);
        rt.ready.clear();
        rt.procs.get_mut(&0).expect("p0").state =
            LocalProcState::Waiting(LocalWait::Receive { timer_id: 20 });

        rt.apply_worker_event(crate::scheduler::types::WorkerEvent::WakeReceive {
            pid: 0,
            mailbox_id: 1,
            want_signals: false,
            dest_reg: 0,
            result_ty: 0,
            next_pc: 1,
            timer_id: 10,
        });
        assert!(matches!(
            rt.procs.get(&0).expect("p0").state,
            LocalProcState::Waiting(LocalWait::Receive { timer_id: 20 })
        ));
        assert!(rt.ready.is_empty());

        rt.apply_worker_event(crate::scheduler::types::WorkerEvent::ReceiveClosed {
            pid: 0,
            dest_reg: 0,
            result_ty: 0,
            next_pc: 1,
            timer_id: 10,
        });
        assert!(matches!(
            rt.procs.get(&0).expect("p0").state,
            LocalProcState::Waiting(LocalWait::Receive { timer_id: 20 })
        ));
        assert!(rt.ready.is_empty());

        rt.apply_worker_event(crate::scheduler::types::WorkerEvent::WakeReceive {
            pid: 0,
            mailbox_id: 1,
            want_signals: false,
            dest_reg: 0,
            result_ty: 0,
            next_pc: 1,
            timer_id: 20,
        });
        assert!(matches!(
            rt.procs.get(&0).expect("p0").state,
            LocalProcState::CompletingReceive { mailbox_id: 1, .. }
        ));
        assert_eq!(rt.ready.front().copied(), Some(0));
    }

    #[test]
    fn close_mailbox_marks_shared_atomic_closed_flag_and_suppresses_drop_push() {
        let image = make_image();
        let heap = Heap::new(1024 * 1024);
        let mut host = HostContext::stdio(Vec::new(), Vec::new());
        let mut rt = make_rt(&image, &heap, &mut host);

        let closed = Arc::new(AtomicBool::new(false));
        let handle = mo_heap::MailboxHandle {
            mailbox_id: 42,
            owner_pid: 0,
            scheduler_id: rt.scheduler_id,
            closed: Arc::clone(&closed),
            on_drop: Rc::clone(&rt.dropped_mailboxes),
        };
        rt.driver.with_coord(|c, _| {
            c.mailboxes.insert(
                42,
                MailboxSlot {
                    owner_pid: 0,
                    generation: 1,
                    msg_ty: 0,
                    capacity: 4,
                    queue: VecDeque::new(),
                    data_count: 0,
                    signal_count: 0,
                    closed: Arc::clone(&closed),
                    send_waiters: VecDeque::new(),
                    recv_waiter: None,
                    attached_monitors: BTreeSet::new(),
                },
            );
            c.procs.get_mut(&0).expect("p0").owned_mailboxes.push(42);
        });

        rt.close_mailbox(42);
        assert!(closed.load(Ordering::Acquire));
        assert!(rt.driver.read_coord(|c| !c.mailboxes.contains_key(&42)));

        drop(handle);
        assert!(rt.dropped_mailboxes.borrow().is_empty());
        assert!(rt.check_invariants().is_ok());
    }
}
