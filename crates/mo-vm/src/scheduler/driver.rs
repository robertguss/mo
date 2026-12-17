use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mo_def::limits::MO_LIMIT_PROCESS_IO_WORKERS;
use mo_host::{BlockingIoWork, IoPool};

use super::coord::CoordState;
use super::sim::SimDriver;
use super::types::{
    IoCompletion, MAX_PENDING_SPAWNS, SimCompletion, SimFlightToken, SpawnJob, WorkerEvent,
};

struct WakeState {
    events: VecDeque<WorkerEvent>,
    nudged: bool,
}

pub(crate) struct WorkerWake {
    state: Mutex<WakeState>,
    cv: Condvar,
}

impl WorkerWake {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(WakeState {
                events: VecDeque::new(),
                nudged: false,
            }),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn push(&self, ev: WorkerEvent) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.events.push_back(ev);
        st.nudged = true;
        self.cv.notify_one();
    }

    pub(crate) fn nudge(&self) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.nudged = true;
        self.cv.notify_one();
    }

    pub(crate) fn drain(&self, out: &mut Vec<WorkerEvent>) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        out.extend(st.events.drain(..));
        st.nudged = false;
    }

    pub(crate) fn wait(&self, timeout: Option<Duration>) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !st.events.is_empty() || st.nudged {
            st.nudged = false;
            return;
        }
        match timeout {
            Some(dur) if dur.is_zero() => {}
            Some(dur) => {
                let (mut guard, _) = self
                    .cv
                    .wait_timeout(st, dur)
                    .unwrap_or_else(PoisonError::into_inner);
                guard.nudged = false;
            }
            None => {
                let mut guard = self.cv.wait(st).unwrap_or_else(PoisonError::into_inner);
                guard.nudged = false;
            }
        }
    }
}

struct PurgeSyncState {
    epoch: u64,
    acked: usize,
    target: usize,
}

pub(crate) struct PurgeSync {
    state: Mutex<PurgeSyncState>,
    cv: Condvar,
}

impl PurgeSync {
    fn new() -> Self {
        Self {
            state: Mutex::new(PurgeSyncState {
                epoch: 0,
                acked: 0,
                target: 0,
            }),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn begin(&self, target: usize) -> u64 {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.epoch = st.epoch.wrapping_add(1).max(1);
        st.acked = 0;
        st.target = target;
        st.epoch
    }

    pub(crate) fn ack(&self, epoch: u64) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.epoch == epoch {
            st.acked += 1;
            if st.acked >= st.target {
                self.cv.notify_all();
            }
        }
    }

    pub(crate) fn notify_worker_exit(&self) {
        let _st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.cv.notify_all();
    }

    pub(crate) fn wait(
        &self,
        epoch: u64,
        timeout: Duration,
        live_remote_workers: &AtomicUsize,
        shutdown: &AtomicBool,
    ) {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while st.epoch == epoch && st.acked < st.target {
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            let live = live_remote_workers.load(Ordering::Acquire);
            if st.acked >= live {
                break;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (guard, timeout_res) = self
                .cv
                .wait_timeout(st, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            st = guard;
            if timeout_res.timed_out() {
                break;
            }
        }
    }
}

pub(crate) enum WorkSliceReserve {
    Unlimited,
    Budget(u64),
    WaitForRefund,
    Exhausted,
}

struct SimReplyBridge {
    worker_id: usize,
    pid: u64,
    call_id: u64,
    cancel: Arc<AtomicBool>,
    flight: Arc<SimFlightToken>,
    wakes: Arc<Vec<WorkerWake>>,
    pending_events: Arc<AtomicUsize>,
    sent: bool,
}

impl SimReplyBridge {
    fn deliver(mut self, reply: crate::actor_bridge::ActorCallReply) {
        self.sent = true;
        self.pending_events.fetch_add(1, Ordering::AcqRel);
        self.wakes[self.worker_id].push(WorkerEvent::SimComplete(SimCompletion {
            pid: self.pid,
            call_id: self.call_id,
            reply,
        }));
        self.flight.release();
    }
}

impl Drop for SimReplyBridge {
    fn drop(&mut self) {
        if self.sent {
            return;
        }
        if !self.cancel.load(Ordering::Acquire) {
            self.pending_events.fetch_add(1, Ordering::AcqRel);
            self.wakes[self.worker_id].push(WorkerEvent::SimComplete(SimCompletion {
                pid: self.pid,
                call_id: self.call_id,
                reply: crate::actor_bridge::ActorCallReply::Down,
            }));
        } else {
            self.wakes[self.worker_id].nudge();
            if self.worker_id != 0 {
                self.wakes[0].nudge();
            }
        }
        self.flight.release();
    }
}

pub(crate) struct RealHub {
    pub(crate) max_workers: usize,
    pub(crate) active_workers: AtomicUsize,
    pub(crate) live_remote_workers: AtomicUsize,
    pub(crate) workers_started: AtomicBool,
    pub(crate) start: Instant,
    pub(crate) state: Mutex<CoordState>,
    pub(crate) spawn_deques: Vec<Mutex<VecDeque<SpawnJob>>>,
    pub(crate) pending_spawns: AtomicUsize,
    pub(crate) pending_events: Arc<AtomicUsize>,
    pub(crate) total_steps: AtomicU64,
    pub(crate) has_work_limit: bool,
    pub(crate) work_remaining: AtomicU64,
    pub(crate) active_work_holders: AtomicUsize,
    pub(crate) next_spawn_rr: AtomicUsize,
    pub(crate) next_timer_id: AtomicU64,
    pub(crate) total_timers: AtomicUsize,
    pub(crate) next_io_id: AtomicU64,
    pub(crate) total_in_flight_io: Arc<AtomicUsize>,
    pub(crate) actor_call_timeout: Duration,
    pub(crate) idle_mask: AtomicU64,
    pub(crate) shutdown: AtomicBool,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) wakes: Arc<Vec<WorkerWake>>,
    pub(crate) io_pool: Mutex<Option<IoPool>>,
    pub(crate) worker_handles: Mutex<Vec<JoinHandle<()>>>,
    pub(crate) purge_sync: PurgeSync,
}

impl RealHub {
    pub(crate) fn new(
        max_workers: usize,
        work_remaining: Option<u64>,
        coord: CoordState,
        actor_call_timeout: Duration,
    ) -> Arc<Self> {
        let slots = max_workers.max(1);
        let mut spawn_deques = Vec::with_capacity(slots);
        let mut wakes = Vec::with_capacity(slots);
        for _ in 0..slots {
            spawn_deques.push(Mutex::new(VecDeque::new()));
            wakes.push(WorkerWake::new());
        }
        Arc::new(Self {
            max_workers: slots,
            active_workers: AtomicUsize::new(1),
            live_remote_workers: AtomicUsize::new(0),
            workers_started: AtomicBool::new(slots <= 1),
            start: Instant::now(),
            state: Mutex::new(coord),
            spawn_deques,
            pending_spawns: AtomicUsize::new(0),
            pending_events: Arc::new(AtomicUsize::new(0)),
            total_steps: AtomicU64::new(0),
            has_work_limit: work_remaining.is_some(),
            work_remaining: AtomicU64::new(work_remaining.unwrap_or(0)),
            active_work_holders: AtomicUsize::new(0),
            next_spawn_rr: AtomicUsize::new(1),
            next_timer_id: AtomicU64::new(1),
            total_timers: AtomicUsize::new(0),
            next_io_id: AtomicU64::new(1),
            total_in_flight_io: Arc::new(AtomicUsize::new(0)),
            actor_call_timeout,
            idle_mask: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
            cancel: Arc::new(AtomicBool::new(false)),
            wakes: Arc::new(wakes),
            io_pool: Mutex::new(None),
            worker_handles: Mutex::new(Vec::new()),
            purge_sync: PurgeSync::new(),
        })
    }

    pub(crate) fn now_us(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    pub(crate) fn active_worker_count(&self) -> usize {
        self.active_workers.load(Ordering::Acquire)
    }

    pub(crate) fn deliver_remote_wakes(&self, wakes: Vec<(usize, WorkerEvent)>) {
        let active = self.active_worker_count();
        for (wid, ev) in wakes {
            if wid < active {
                self.pending_events.fetch_add(1, Ordering::AcqRel);
                self.wakes[wid].push(ev);
            }
        }
    }

    pub(crate) fn try_reserve_spawn_slot(&self) -> bool {
        if self.active_worker_count() <= 1 {
            return false;
        }
        self.pending_spawns
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur < MAX_PENDING_SPAWNS).then_some(cur + 1)
            })
            .is_ok()
    }

    pub(crate) fn release_spawn_slot(&self) {
        self.pending_spawns.fetch_sub(1, Ordering::AcqRel);
    }

    pub(crate) fn push_spawn_job_reserved(&self, job: SpawnJob) {
        let active = self.active_worker_count();
        let target = self.pick_spawn_worker(active);
        {
            let mut dq = self.spawn_deques[target]
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            dq.push_back(job);
        }
        self.wakes[target].nudge();
    }

    fn pick_spawn_worker(&self, active: usize) -> usize {
        if active <= 1 {
            return 0;
        }
        let idle = self.idle_mask.load(Ordering::Acquire);
        let mask = if active >= 64 {
            u64::MAX
        } else {
            (1u64 << active) - 1
        };
        let remote_idle = (idle & mask) & !1u64;
        if remote_idle != 0 {
            let wid = remote_idle.trailing_zeros() as usize;
            if wid < active {
                return wid;
            }
        }
        if (idle & 1u64) != 0 {
            return 0;
        }
        self.next_spawn_rr.fetch_add(1, Ordering::Relaxed) % active
    }

    pub(crate) fn steal_spawn_job(&self, worker_id: usize) -> Option<SpawnJob> {
        let active = self.active_worker_count();
        if active <= 1 {
            return None;
        }
        if let Some(job) = self.spawn_deques[worker_id]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
        {
            self.pending_spawns.fetch_sub(1, Ordering::AcqRel);
            return Some(job);
        }
        for offset in 1..active {
            let victim = (worker_id + offset) % active;
            if let Ok(mut dq) = self.spawn_deques[victim].try_lock()
                && let Some(job) = dq.pop_back()
            {
                self.pending_spawns.fetch_sub(1, Ordering::AcqRel);
                return Some(job);
            }
        }
        None
    }

    pub(crate) fn wake_io_reactor(&self) {
        let guard = self.io_pool.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(ref pool) = *guard {
            pool.wake_reactor();
        }
    }

    pub(crate) fn submit_io(&self, worker_id: usize, pid: u64, io_id: u64, work: BlockingIoWork) {
        self.total_in_flight_io.fetch_add(1, Ordering::SeqCst);
        let wakes = Arc::clone(&self.wakes);
        let pending_events = Arc::clone(&self.pending_events);
        let mut pool_guard = self.io_pool.lock().unwrap_or_else(PoisonError::into_inner);
        let pool =
            pool_guard.get_or_insert_with(|| IoPool::new(MO_LIMIT_PROCESS_IO_WORKERS as usize));
        pool.submit_blocking(work, move |done| {
            pending_events.fetch_add(1, Ordering::AcqRel);
            wakes[worker_id].push(WorkerEvent::IoComplete(IoCompletion { pid, io_id, done }));
        });
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "async actor call dispatch binds worker, caller pid, call id, cancellation, flight token, and target"
    )]
    pub(crate) fn submit_sim_call(
        &self,
        worker_id: usize,
        pid: u64,
        call_id: u64,
        cancel: Arc<AtomicBool>,
        flight: Arc<SimFlightToken>,
        target: crate::actor_bridge::AsyncSimTarget,
        tool: u32,
        tool_name: &str,
        encoded_args: Vec<Vec<u8>>,
    ) {
        let bridge = SimReplyBridge {
            worker_id,
            pid,
            call_id,
            cancel: Arc::clone(&cancel),
            flight,
            wakes: Arc::clone(&self.wakes),
            pending_events: Arc::clone(&self.pending_events),
            sent: false,
        };
        target.call_async(
            tool,
            tool_name,
            encoded_args,
            cancel,
            Box::new(move |reply| bridge.deliver(reply)),
        );
    }

    pub(crate) fn reserve_work_slice(&self, cap: u64) -> WorkSliceReserve {
        if !self.has_work_limit {
            return WorkSliceReserve::Unlimited;
        }
        let active = self.active_worker_count() as u64;
        let mut taken = 0u64;
        let _ = self
            .work_remaining
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let fair_cap = if active > 1 {
                    cap.min((cur / active).max(1))
                } else {
                    cap
                };
                let take = cur.min(fair_cap);
                taken = take;
                Some(cur - take)
            });
        if taken > 0 {
            self.active_work_holders.fetch_add(1, Ordering::AcqRel);
            WorkSliceReserve::Budget(taken)
        } else if self.active_work_holders.load(Ordering::Acquire) > 0 {
            WorkSliceReserve::WaitForRefund
        } else {
            WorkSliceReserve::Exhausted
        }
    }

    pub(crate) fn finish_work_slice(&self, unused: u64) -> bool {
        if !self.has_work_limit {
            return false;
        }
        if unused > 0 {
            self.work_remaining.fetch_add(unused, Ordering::AcqRel);
        }
        let prev_holders = self.active_work_holders.fetch_sub(1, Ordering::AcqRel);
        unused == 0 && prev_holders == 1 && self.work_remaining.load(Ordering::Acquire) == 0
    }

    pub(crate) fn join_workers(&self) {
        self.cancel.store(true, Ordering::Release);
        self.wake_io_reactor();
        self.shutdown.store(true, Ordering::SeqCst);
        let active = self.active_worker_count();
        for wake in self.wakes.iter().take(active).skip(1) {
            wake.nudge();
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut guard = self
                .worker_handles
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

pub(crate) struct SimState {
    pub(crate) coord: CoordState,
    pub(crate) sim: SimDriver,
    pub(crate) work_remaining: Option<u64>,
    pub(crate) next_timer_id: u64,
    pub(crate) total_steps: u64,
}

pub(crate) enum ExecDriver {
    Sim(Box<SimState>),
    Real { hub: Arc<RealHub> },
}

impl ExecDriver {
    pub(crate) fn new_sim(coord: CoordState, sim: SimDriver, work_remaining: Option<u64>) -> Self {
        Self::Sim(Box::new(SimState {
            coord,
            sim,
            work_remaining,
            next_timer_id: 1,
            total_steps: 0,
        }))
    }

    pub(crate) fn new_real(hub: Arc<RealHub>) -> Self {
        Self::Real { hub }
    }

    pub(crate) fn is_simulated(&self) -> bool {
        matches!(self, Self::Sim(_))
    }

    pub(crate) fn now_us(&self) -> u64 {
        match self {
            Self::Sim(state) => state.sim.virtual_now_us,
            Self::Real { hub } => hub.now_us(),
        }
    }

    pub(crate) fn active_workers(&self) -> usize {
        match self {
            Self::Sim(_) => 1,
            Self::Real { hub } => hub.active_worker_count(),
        }
    }

    pub(crate) fn next_timer_id(&mut self) -> u64 {
        match self {
            Self::Sim(state) => {
                let id = state.next_timer_id;
                state.next_timer_id += 1;
                id
            }
            Self::Real { hub } => {
                let id = hub.next_timer_id.fetch_add(1, Ordering::Relaxed);
                hub.total_timers.fetch_add(1, Ordering::SeqCst);
                id
            }
        }
    }

    pub(crate) fn dec_timer_count(&self) {
        if let Self::Real { hub } = self {
            hub.total_timers.fetch_sub(1, Ordering::SeqCst);
        }
    }

    pub(crate) fn next_io_id(&self) -> u64 {
        match self {
            Self::Sim(_) => unreachable!("IO only submitted in Real mode"),
            Self::Real { hub } => hub.next_io_id.fetch_add(1, Ordering::Relaxed),
        }
    }

    pub(crate) fn add_steps(&mut self, steps: u64) {
        if steps == 0 {
            return;
        }
        match self {
            Self::Sim(state) => state.total_steps += steps,
            Self::Real { hub } => {
                hub.total_steps.fetch_add(steps, Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn total_steps(&self) -> u64 {
        match self {
            Self::Sim(state) => state.total_steps,
            Self::Real { hub } => hub.total_steps.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn with_coord<R>(
        &mut self,
        f: impl FnOnce(&mut CoordState, Option<&mut SimDriver>) -> R,
    ) -> R {
        match self {
            Self::Sim(state) => f(&mut state.coord, Some(&mut state.sim)),
            Self::Real { hub } => {
                let mut st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
                f(&mut st, None)
            }
        }
    }

    pub(crate) fn read_coord<R>(&self, f: impl FnOnce(&CoordState) -> R) -> R {
        match self {
            Self::Sim(state) => f(&state.coord),
            Self::Real { hub } => {
                let st = hub.state.lock().unwrap_or_else(PoisonError::into_inner);
                f(&st)
            }
        }
    }
}
