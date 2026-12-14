use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::error::Error;

use mo_bytecode::types::TypeTable;
use mo_bytecode::{
    BYTECODE_FLAGS_NONE, BYTECODE_MAGIC, BYTECODE_MAJOR, BYTECODE_MINOR, BytecodeFile, Header,
};

use super::*;

struct TestRng(u64);

impl TestRng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn pick(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
}

fn empty_image() -> Result<Image, Box<dyn Error>> {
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
    let verified = mo_bytecode::verify_file(&file).map_err(|e| e.to_string())?;
    Image::init(verified, Limits::default()).map_err(|b| b.1.reason.into())
}

fn empty_stack() -> VmStack {
    VmStack {
        frames: Vec::new(),
        regs: Vec::new(),
        states: Vec::new(),
        scratch_args: Vec::new(),
    }
}

fn make_test_scheduler<'a>(
    image: &'a Image,
    root_heap: &'a Heap,
    host: &'a mut HostContext,
    config: SimConfig,
) -> Scheduler<'a, 'a, 'a> {
    let limits = Limits::default();
    let mut procs = HashMap::new();
    procs.insert(
        0,
        ProcessVm {
            generation: 1,
            code_swap_pending: false,
            heap: ProcHeap::Borrowed(root_heap),
            limits,
            stack: empty_stack(),
            stack_bytes: 0,
            state: ProcState::Runnable,
            owned_mailboxes: Vec::new(),
            trap_exits_mailboxes: Vec::new(),
            links: BTreeSet::new(),
            outgoing_monitors: BTreeSet::new(),
            incoming_monitors: BTreeSet::new(),
            stop_waiters: Vec::new(),
            budget: None,
        },
    );
    let mut ready_queue = VecDeque::new();
    ready_queue.push_back(0);
    Scheduler {
        engine: crate::Engine::Vm,
        scheduler_id: 1,
        code_server: crate::code_server::CodeServer::single(image),
        old_process_count: 0,
        upgrade_rx: None,
        pending_drain: None,
        host,
        root_limits: limits,
        root_hash_key: root_heap.hash_key(),
        work_remaining: None,
        keep_running: None,
        observer: None,
        total_steps: 0,
        driver: SchedulerDriver::Simulated(SimDriver::with_config(config)),
        forced_sim: true,
        trace_scheduling: false,
        bound_caps: Vec::new(),
        procs,
        active_main_pid: 0,
        live_children: 0,
        ready_queue,
        mailboxes: HashMap::new(),
        dropped_mailboxes: Rc::new(RefCell::new(Vec::new())),
        monitors: HashMap::new(),
        timers: BTreeMap::new(),
        timer_deadlines: HashMap::new(),
        fake_http_waiters: Vec::new(),
        last_exit_reasons: HashMap::new(),
        exit_history_order: VecDeque::new(),
        next_pid: 1,
        next_mailbox_id: 1,
        next_monitor_id: 1,
        next_timer_id: 1,
        next_waiter_id: 1,
        next_io_id: 1,
        root_outcome: None,
        rewind_target: None,
        rewind_captured: None,
        scheduler_workers: 1,
    }
}

fn spawn_synthetic_child(
    sched: &mut Scheduler<'_, '_, '_>,
    parent: u64,
    capacity: usize,
    linked: bool,
    budget: &Arc<ChildBudget>,
) -> Option<(u64, u64)> {
    if sched.live_children >= 32
        || sched.mailboxes.len() >= 64
        || !budget.can_reserve()
        || !sched.procs.contains_key(&parent)
    {
        return None;
    }
    let child_pid = sched.next_pid;
    sched.next_pid += 1;
    let mbox_id = sched.next_mailbox_id;
    sched.next_mailbox_id += 1;
    budget.reserve();
    sched.live_children += 1;
    sched.mailboxes.insert(
        mbox_id,
        MailboxSlot {
            owner_pid: child_pid,
            generation: 1,
            msg_ty: 0,
            capacity,
            queue: VecDeque::new(),
            data_count: 0,
            signal_count: 0,
            closed: Rc::new(Cell::new(false)),
            send_waiters: VecDeque::new(),
            recv_waiter: None,
            attached_monitors: BTreeSet::new(),
        },
    );
    let mut links = BTreeSet::new();
    if linked {
        links.insert(parent);
        if let Some(p) = sched.procs.get_mut(&parent) {
            p.links.insert(child_pid);
        }
    }
    sched.procs.insert(
        child_pid,
        ProcessVm {
            generation: 1,
            code_swap_pending: false,
            heap: ProcHeap::Owned(Heap::new(65536)),
            limits: sched.root_limits,
            stack: empty_stack(),
            stack_bytes: 0,
            state: ProcState::Runnable,
            owned_mailboxes: vec![mbox_id],
            trap_exits_mailboxes: Vec::new(),
            links,
            outgoing_monitors: BTreeSet::new(),
            incoming_monitors: BTreeSet::new(),
            stop_waiters: Vec::new(),
            budget: Some(Arc::clone(budget)),
        },
    );
    sched.ready_queue.push_back(child_pid);
    if let SchedulerDriver::Simulated(sim) = &mut sched.driver {
        sim.log(format!("spawn p{child_pid} from=p{parent} linked={linked}"));
    }
    Some((child_pid, mbox_id))
}

fn run_fuzz_seed(
    image: &Image,
    seed: u64,
    duplicate_rate_pct: u8,
) -> Result<(String, usize), Box<dyn Error>> {
    let root_heap = Heap::new(Limits::default().heap_size);
    let mut host = HostContext::stdio(Vec::new(), Vec::new());
    let mut cfg = SimConfig::vopr(seed);
    cfg.duplicate_rate_pct = duplicate_rate_pct;
    let mut sched = make_test_scheduler(image, &root_heap, &mut host, cfg);
    let root_mbox = sched.next_mailbox_id;
    sched.next_mailbox_id += 1;
    sched.mailboxes.insert(
        root_mbox,
        MailboxSlot {
            owner_pid: 0,
            generation: 1,
            msg_ty: 0,
            capacity: 32,
            queue: VecDeque::new(),
            data_count: 0,
            signal_count: 0,
            closed: Rc::new(Cell::new(false)),
            send_waiters: VecDeque::new(),
            recv_waiter: None,
            attached_monitors: BTreeSet::new(),
        },
    );
    if let Some(root) = sched.procs.get_mut(&0) {
        root.owned_mailboxes.push(root_mbox);
        root.trap_exits_mailboxes.push(root_mbox);
    }
    let root_budget = ChildBudget::root();
    let mut rng = TestRng(seed ^ 0x517c_c1b7_2722_0a95);

    let mut sent_seq: HashMap<(u64, u64), u64> = HashMap::new();
    let mut recv_seq: HashMap<(u64, u64), u64> = HashMap::new();
    let mut seen_down: BTreeSet<(u64, u64)> = BTreeSet::new();
    let mut deliveries = 0usize;

    for _ in 0..240 {
        let mut live_pids: Vec<u64> = sched.procs.keys().copied().collect();
        if live_pids.is_empty() {
            break;
        }
        live_pids.sort_unstable();
        let mut live_mboxes: Vec<u64> = sched.mailboxes.keys().copied().collect();
        live_mboxes.sort_unstable();

        match rng.pick(12) {
            0..=1 => {
                let parent = live_pids[rng.pick(live_pids.len())];
                let cap = 2 + rng.pick(8);
                let linked = rng.pick(2) == 0;
                let _ = spawn_synthetic_child(&mut sched, parent, cap, linked, &root_budget);
            }
            2..=4 => {
                if !live_mboxes.is_empty() {
                    let sender = live_pids[rng.pick(live_pids.len())];
                    let mbox_id = live_mboxes[rng.pick(live_mboxes.len())];
                    let has_room = sched
                        .mailboxes
                        .get(&mbox_id)
                        .is_some_and(|m| m.data_count < m.capacity);
                    if has_room {
                        let seq = sent_seq.entry((mbox_id, sender)).or_insert(0);
                        *seq += 1;
                        let payload = seq.to_le_bytes().to_vec();
                        sched.enqueue_data(
                            mbox_id,
                            sender,
                            super::types::MessageEncoding::SameGen(payload),
                        );
                    }
                }
            }
            5..=7 => {
                if !live_mboxes.is_empty() {
                    let mbox_id = live_mboxes[rng.pick(live_mboxes.len())];
                    let want_signals = rng.pick(2) == 0;
                    if let Some(entry) = sched.pop_mailbox_entry(mbox_id, want_signals) {
                        deliveries += 1;
                        match entry {
                            MailboxEntry::Data { sender, bytes } => {
                                assert!(
                                    !seen_down.contains(&(mbox_id, sender)),
                                    "data from p{sender} delivered after Down on m{mbox_id}"
                                );
                                let raw = match &bytes {
                                    super::types::MessageEncoding::SameGen(b)
                                    | super::types::MessageEncoding::CrossGen(b) => b,
                                };
                                let mut arr = [0u8; 8];
                                arr.copy_from_slice(&raw[..8]);
                                let seq = u64::from_le_bytes(arr);
                                let prev = recv_seq.entry((mbox_id, sender)).or_insert(0);
                                if duplicate_rate_pct == 0 {
                                    assert!(
                                        seq > *prev,
                                        "per-sender FIFO violated on m{mbox_id} from p{sender}: got {seq} after {prev}"
                                    );
                                } else {
                                    assert!(
                                        seq >= *prev,
                                        "per-sender monotonic order violated under duplicates on m{mbox_id} from p{sender}: got {seq} after {prev}"
                                    );
                                }
                                *prev = seq;
                            }
                            MailboxEntry::Signal(SignalKind::Down { target_pid, .. }) => {
                                seen_down.insert((mbox_id, target_pid));
                            }
                            MailboxEntry::Signal(
                                SignalKind::Exit { .. } | SignalKind::CodeSwap,
                            ) => {}
                        }
                    }
                }
            }
            8 => {
                if !live_mboxes.is_empty() && live_pids.len() > 1 {
                    let mbox_id = live_mboxes[rng.pick(live_mboxes.len())];
                    let watcher = sched.mailboxes[&mbox_id].owner_pid;
                    let target = live_pids[rng.pick(live_pids.len())];
                    if target != 0 && target != watcher {
                        let mon_id = sched.next_monitor_id;
                        sched.next_monitor_id += 1;
                        sched.monitors.insert(
                            mon_id,
                            MonitorEntry {
                                watcher_pid: watcher,
                                dest_mailbox_id: mbox_id,
                                target_pid: target,
                            },
                        );
                        if let Some(w) = sched.procs.get_mut(&watcher) {
                            w.outgoing_monitors.insert(mon_id);
                        }
                        if let Some(t) = sched.procs.get_mut(&target) {
                            t.incoming_monitors.insert(mon_id);
                        }
                        if let Some(slot) = sched.mailboxes.get_mut(&mbox_id) {
                            slot.attached_monitors.insert(mon_id);
                        }
                    }
                }
            }
            9 => {
                if !live_mboxes.is_empty() {
                    let mbox_id = live_mboxes[rng.pick(live_mboxes.len())];
                    let owner = sched.mailboxes[&mbox_id].owner_pid;
                    if let Some(p) = sched.procs.get_mut(&owner) {
                        p.trap_exits_mailboxes.retain(|&id| id != mbox_id);
                        p.trap_exits_mailboxes.push(mbox_id);
                    }
                }
                if live_pids.len() > 1 {
                    let a = live_pids[rng.pick(live_pids.len())];
                    let b = live_pids[rng.pick(live_pids.len())];
                    if a != b {
                        if let Some(pa) = sched.procs.get_mut(&a) {
                            pa.links.insert(b);
                        }
                        if let Some(pb) = sched.procs.get_mut(&b) {
                            pb.links.insert(a);
                        }
                    }
                }
            }
            10 => {
                let non_root: Vec<u64> = live_pids.into_iter().filter(|&p| p != 0).collect();
                if !non_root.is_empty() {
                    let victim = non_root[rng.pick(non_root.len())];
                    let reason = match rng.pick(4) {
                        0 => ExitReason::Normal,
                        1 => ExitReason::Killed,
                        2 => ExitReason::OutOfMemory,
                        _ => ExitReason::SimulatedCrash,
                    };
                    sched.terminate_process(victim, reason);
                }
            }
            _ => {
                let non_root_mboxes: Vec<u64> = live_mboxes
                    .into_iter()
                    .filter(|&m| m != root_mbox)
                    .collect();
                if !non_root_mboxes.is_empty() {
                    let mbox_id = non_root_mboxes[rng.pick(non_root_mboxes.len())];
                    sched.close_mailbox(mbox_id);
                }
            }
        }
        sched.check_invariants().map_err(std::io::Error::other)?;
    }

    sched.shutdown_children();
    sched.check_invariants().map_err(std::io::Error::other)?;
    assert_eq!(sched.live_children, 0);
    assert!(sched.mailboxes.is_empty());
    assert!(sched.monitors.is_empty());
    assert!(sched.timers.is_empty());
    assert_eq!(root_budget.used.load(Ordering::Acquire), 0);

    let trace = match sched.driver {
        SchedulerDriver::Simulated(sim) => sim.into_report().render_trace(),
        SchedulerDriver::Real { .. } => unreachable!("test uses simulated driver"),
    };
    Ok((trace, deliveries))
}

#[test]
fn vopr_scheduler_property_fuzzer_invariants_fifo_and_determinism() -> Result<(), Box<dyn Error>> {
    let image = empty_image()?;
    let mut total_deliveries = 0usize;
    for seed in 1u64..=64 {
        let dup_rate = if seed % 4 == 0 { 25 } else { 0 };
        let (trace_a, deliveries_a) = run_fuzz_seed(&image, seed, dup_rate)?;
        let (trace_b, deliveries_b) = run_fuzz_seed(&image, seed, dup_rate)?;
        assert_eq!(
            trace_a, trace_b,
            "non-deterministic scheduler trace for seed {seed}"
        );
        assert_eq!(deliveries_a, deliveries_b);
        total_deliveries += deliveries_a;
    }
    assert!(total_deliveries > 500);
    Ok(())
}

#[test]
fn vopr_per_sender_fifo_holds_while_cross_sender_order_varies() -> Result<(), Box<dyn Error>> {
    let image = empty_image()?;
    let mut observed_orders: BTreeSet<Vec<(u64, u64)>> = BTreeSet::new();
    for seed in 1u64..=32 {
        let root_heap = Heap::new(Limits::default().heap_size);
        let mut host = HostContext::stdio(Vec::new(), Vec::new());
        let mut sched = make_test_scheduler(&image, &root_heap, &mut host, SimConfig::vopr(seed));
        let budget = ChildBudget::root();
        let Some((_recv_pid, mbox_id)) = spawn_synthetic_child(&mut sched, 0, 64, false, &budget)
        else {
            return Err("failed to spawn receiver".into());
        };
        for seq in 0u64..6 {
            for sender in 1u64..=4 {
                sched.enqueue_data(
                    mbox_id,
                    sender,
                    super::types::MessageEncoding::SameGen(seq.to_le_bytes().to_vec()),
                );
            }
        }
        let mut per_sender_last: HashMap<u64, u64> = HashMap::new();
        let mut order = Vec::new();
        while let Some(entry) = sched.pop_mailbox_entry(mbox_id, true) {
            let MailboxEntry::Data { sender, bytes } = entry else {
                return Err("unexpected signal".into());
            };
            let raw = match &bytes {
                super::types::MessageEncoding::SameGen(b)
                | super::types::MessageEncoding::CrossGen(b) => b,
            };
            let mut arr = [0u8; 8];
            arr.copy_from_slice(&raw[..8]);
            let seq = u64::from_le_bytes(arr);
            let expected = per_sender_last.get(&sender).map_or(0, |v| v + 1);
            assert_eq!(seq, expected, "per-sender FIFO broken for sender {sender}");
            per_sender_last.insert(sender, seq);
            order.push((sender, seq));
        }
        assert_eq!(order.len(), 24);
        observed_orders.insert(order);
        sched.shutdown_children();
        sched.check_invariants().map_err(std::io::Error::other)?;
    }
    assert!(
        observed_orders.len() > 1,
        "expected VOPR reordering to explore multiple legal cross-sender interleavings"
    );
    Ok(())
}
