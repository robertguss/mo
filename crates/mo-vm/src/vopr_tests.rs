use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::error::Error;
use std::sync::atomic::AtomicBool;

use mo_bytecode::types::TypeTable;
use mo_bytecode::{
    BYTECODE_FLAGS_NONE, BYTECODE_MAGIC, BYTECODE_MAJOR, BYTECODE_MINOR, BytecodeFile, Header,
};

use super::types::{ChildBudget, MailboxEntry, MailboxSlot, MonitorEntry, ProcMeta};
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

fn make_test_runtime<'a>(
    image: &'a Image,
    root_heap: &'a Heap,
    host: &'a mut HostContext,
    config: SimConfig,
) -> WorkerRuntime<'a, 'a, 'a> {
    let limits = Limits::default();
    let mut procs = HashMap::new();
    procs.insert(
        0,
        LocalProc {
            generation: 1,
            heap: ProcHeap::Borrowed(root_heap),
            limits,
            stack: empty_stack(),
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
        root_limits: limits,
        root_budget: root_heap.budget().clone(),
        root_hash_key: root_heap.hash_key(),
        keep_running: None,
        observer: None,
        driver: ExecDriver::new_sim(
            CoordState::new(1, 1, root_heap.budget().clone()),
            SimDriver::with_config(config),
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

fn spawn_synthetic_child(
    rt: &mut WorkerRuntime<'_, '_, '_>,
    parent: u64,
    capacity: usize,
    linked: bool,
    budget: &Arc<ChildBudget>,
) -> Option<(u64, u64)> {
    let spawned = rt.driver.with_coord(|st, sim| {
        if st.live_children >= 32
            || st.mailboxes.len() >= 64
            || !budget.can_reserve()
            || !st.procs.contains_key(&parent)
        {
            return None;
        }
        if !budget.try_reserve() {
            return None;
        }
        let child_pid = st.next_pid;
        st.next_pid += 1;
        let mbox_id = st.next_mailbox_id;
        st.next_mailbox_id += 1;
        st.live_children += 1;
        st.mailboxes.insert(
            mbox_id,
            MailboxSlot {
                owner_pid: child_pid,
                generation: 1,
                msg_ty: 0,
                capacity,
                queue: VecDeque::new(),
                data_count: 0,
                signal_count: 0,
                closed: Arc::new(AtomicBool::new(false)),
                send_waiters: VecDeque::new(),
                recv_waiter: None,
                attached_monitors: BTreeSet::new(),
            },
        );
        let mut links = BTreeSet::new();
        if linked {
            links.insert(parent);
            if let Some(p) = st.procs.get_mut(&parent) {
                p.links.insert(child_pid);
            }
        }
        st.procs.insert(
            child_pid,
            ProcMeta::new(1, Some(0), vec![mbox_id], links, Some(Arc::clone(budget))),
        );
        if let Some(sim) = sim {
            sim.log(format!("spawn p{child_pid} from=p{parent} linked={linked}"));
        }
        Some((child_pid, mbox_id))
    })?;
    let (child_pid, mbox_id) = spawned;
    rt.procs.insert(
        child_pid,
        LocalProc {
            generation: 1,
            heap: ProcHeap::Owned(Heap::with_budget_and_hash_key(
                rt.root_budget.child(65536),
                rt.root_hash_key,
            )),
            limits: rt.root_limits,
            stack: empty_stack(),
            stack_bytes: 0,
            state: LocalProcState::Runnable,
        },
    );
    rt.ready.push_back(child_pid);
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
    let mut rt = make_test_runtime(image, &root_heap, &mut host, cfg);
    let root_mbox = rt.driver.with_coord(|st, _| {
        let id = st.next_mailbox_id;
        st.next_mailbox_id += 1;
        st.mailboxes.insert(
            id,
            MailboxSlot {
                owner_pid: 0,
                generation: 1,
                msg_ty: 0,
                capacity: 32,
                queue: VecDeque::new(),
                data_count: 0,
                signal_count: 0,
                closed: Arc::new(AtomicBool::new(false)),
                send_waiters: VecDeque::new(),
                recv_waiter: None,
                attached_monitors: BTreeSet::new(),
            },
        );
        if let Some(root) = st.procs.get_mut(&0) {
            root.owned_mailboxes.push(id);
            root.trap_exits_mailboxes.push(id);
        }
        id
    });
    let root_budget = ChildBudget::root();
    let mut rng = TestRng(seed ^ 0x517c_c1b7_2722_0a95);

    let mut sent_seq: HashMap<(u64, u64), u64> = HashMap::new();
    let mut recv_seq: HashMap<(u64, u64), u64> = HashMap::new();
    let mut seen_down: BTreeSet<(u64, u64)> = BTreeSet::new();
    let mut deliveries = 0usize;

    for _ in 0..240 {
        let (mut live_pids, mut live_mboxes): (Vec<u64>, Vec<u64>) = rt.driver.read_coord(|st| {
            (
                st.procs.keys().copied().collect(),
                st.mailboxes.keys().copied().collect(),
            )
        });
        if live_pids.is_empty() {
            break;
        }
        live_pids.sort_unstable();
        live_mboxes.sort_unstable();

        match rng.pick(12) {
            0..=1 => {
                let parent = live_pids[rng.pick(live_pids.len())];
                let cap = 2 + rng.pick(8);
                let linked = rng.pick(2) == 0;
                let _ = spawn_synthetic_child(&mut rt, parent, cap, linked, &root_budget);
            }
            2..=4 => {
                if !live_mboxes.is_empty() {
                    let sender = live_pids[rng.pick(live_pids.len())];
                    let mbox_id = live_mboxes[rng.pick(live_mboxes.len())];
                    let has_room = rt.driver.read_coord(|st| {
                        st.mailboxes
                            .get(&mbox_id)
                            .is_some_and(|m| m.data_count < m.capacity)
                    });
                    if has_room {
                        let seq = sent_seq.entry((mbox_id, sender)).or_insert(0);
                        *seq += 1;
                        let payload = mo_heap::ChargedBytes::from_vec(
                            rt.root_budget.clone(),
                            seq.to_le_bytes().to_vec(),
                        )
                        .map_err(|_| std::io::Error::other("oom"))?;
                        let mut wakes = Vec::new();
                        rt.driver.with_coord(|st, sim| {
                            st.enqueue_data(
                                &mut wakes,
                                mbox_id,
                                sender,
                                super::types::MessageEncoding::SameGen(payload),
                                sim,
                            );
                        });
                        rt.deliver_wakes(wakes);
                    }
                }
            }
            5..=7 => {
                if !live_mboxes.is_empty() {
                    let mbox_id = live_mboxes[rng.pick(live_mboxes.len())];
                    let want_signals = rng.pick(2) == 0;
                    let popped = rt
                        .driver
                        .with_coord(|st, sim| st.pop_mailbox_entry(mbox_id, want_signals, sim));
                    if let Some(entry) = popped {
                        deliveries += 1;
                        match entry {
                            MailboxEntry::Data { sender, bytes } => {
                                assert!(
                                    !seen_down.contains(&(mbox_id, sender)),
                                    "data from p{sender} delivered after Down on m{mbox_id}"
                                );
                                let raw = bytes.as_slice();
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
                    let target = live_pids[rng.pick(live_pids.len())];
                    rt.driver.with_coord(|st, _| {
                        let watcher = st.mailboxes[&mbox_id].owner_pid;
                        if target != 0 && target != watcher {
                            let mon_id = st.next_monitor_id;
                            st.next_monitor_id += 1;
                            st.monitors.insert(
                                mon_id,
                                MonitorEntry {
                                    watcher_pid: watcher,
                                    dest_mailbox_id: mbox_id,
                                    target_pid: target,
                                },
                            );
                            if let Some(w) = st.procs.get_mut(&watcher) {
                                w.outgoing_monitors.insert(mon_id);
                            }
                            if let Some(t) = st.procs.get_mut(&target) {
                                t.incoming_monitors.insert(mon_id);
                            }
                            if let Some(slot) = st.mailboxes.get_mut(&mbox_id) {
                                slot.attached_monitors.insert(mon_id);
                            }
                        }
                    });
                }
            }
            9 => {
                let mbox_opt =
                    (!live_mboxes.is_empty()).then(|| live_mboxes[rng.pick(live_mboxes.len())]);
                let pair_opt = (live_pids.len() > 1).then(|| {
                    (
                        live_pids[rng.pick(live_pids.len())],
                        live_pids[rng.pick(live_pids.len())],
                    )
                });
                rt.driver.with_coord(|st, _| {
                    if let Some(mbox_id) = mbox_opt {
                        let owner = st.mailboxes[&mbox_id].owner_pid;
                        if let Some(p) = st.procs.get_mut(&owner) {
                            p.trap_exits_mailboxes.retain(|&id| id != mbox_id);
                            p.trap_exits_mailboxes.push(mbox_id);
                        }
                    }
                    if let Some((a, b)) = pair_opt
                        && a != b
                    {
                        if let Some(pa) = st.procs.get_mut(&a) {
                            pa.links.insert(b);
                        }
                        if let Some(pb) = st.procs.get_mut(&b) {
                            pb.links.insert(a);
                        }
                    }
                });
            }
            10 => {
                let non_root: Vec<u64> = live_pids.into_iter().filter(|&p| p != 0).collect();
                if !non_root.is_empty() {
                    let victim = non_root[rng.pick(non_root.len())];
                    let reason = match rng.pick(5) {
                        0 => ExitReason::Normal,
                        1 => ExitReason::Killed,
                        2 => ExitReason::OutOfMemory,
                        3 => ExitReason::stopped("synthetic-vopr-stop"),
                        _ => ExitReason::SimulatedCrash,
                    };
                    rt.terminate_process(victim, reason);
                }
            }
            _ => {
                let non_root_mboxes: Vec<u64> = live_mboxes
                    .into_iter()
                    .filter(|&m| m != root_mbox)
                    .collect();
                if !non_root_mboxes.is_empty() {
                    let mbox_id = non_root_mboxes[rng.pick(non_root_mboxes.len())];
                    rt.close_mailbox(mbox_id);
                }
            }
        }
        rt.check_invariants().map_err(std::io::Error::other)?;
    }

    rt.shutdown_all();
    rt.check_invariants().map_err(std::io::Error::other)?;
    rt.driver.read_coord(|st| {
        assert_eq!(st.live_children, 0);
        assert!(st.mailboxes.is_empty());
        assert!(st.monitors.is_empty());
    });
    assert!(rt.timers.is_empty());
    assert_eq!(root_budget.used.load(Ordering::Acquire), 0);

    let trace = match rt.driver {
        ExecDriver::Sim(state) => state.sim.into_report().render_trace(),
        ExecDriver::Real { .. } => unreachable!("test uses simulated driver"),
    };
    assert_eq!(root_heap.budget().used(), 0);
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
        let mut rt = make_test_runtime(&image, &root_heap, &mut host, SimConfig::vopr(seed));
        let budget = ChildBudget::root();
        let Some((_recv_pid, mbox_id)) = spawn_synthetic_child(&mut rt, 0, 64, false, &budget)
        else {
            return Err("failed to spawn receiver".into());
        };
        for seq in 0u64..6 {
            for sender in 1u64..=4 {
                let mut wakes = Vec::new();
                let payload = mo_heap::ChargedBytes::from_vec(
                    rt.root_budget.clone(),
                    seq.to_le_bytes().to_vec(),
                )
                .map_err(|_| std::io::Error::other("oom"))?;
                rt.driver.with_coord(|st, sim| {
                    st.enqueue_data(
                        &mut wakes,
                        mbox_id,
                        sender,
                        super::types::MessageEncoding::SameGen(payload),
                        sim,
                    );
                });
                rt.deliver_wakes(wakes);
            }
        }
        let mut per_sender_last: HashMap<u64, u64> = HashMap::new();
        let mut order = Vec::new();
        while let Some(entry) = rt
            .driver
            .with_coord(|st, sim| st.pop_mailbox_entry(mbox_id, true, sim))
        {
            let MailboxEntry::Data { sender, bytes } = entry else {
                return Err("unexpected signal".into());
            };
            let raw = bytes.as_slice();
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
        rt.shutdown_all();
        rt.check_invariants().map_err(std::io::Error::other)?;
    }
    assert!(
        observed_orders.len() > 1,
        "expected VOPR reordering to explore multiple legal cross-sender interleavings"
    );
    Ok(())
}
