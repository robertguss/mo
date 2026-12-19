use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Registry, Token, Waker};

const WAKER_TOKEN: Token = Token(0);
const EVENTS_CAPACITY: usize = 256;
const DEREGISTER_BARRIER_TIMEOUT_MS: u64 = 2000;
const SYNC_CONTROL_POLL_MS: u64 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct OpId(u64);

pub(crate) enum StepStatus {
    Pending {
        fd: RawFd,
        interest: Interest,
        deadline: Option<Instant>,
    },
    Yield {
        deadline: Option<Instant>,
    },
    Done,
}

pub(crate) trait ReactorOp: Send + 'static {
    fn step(&mut self, reg: &mut OpReg<'_>, now: Instant) -> StepStatus;

    fn listener_id(&self) -> Option<u64> {
        None
    }

    fn should_wake_on_control(&self) -> bool {
        false
    }

    fn finish_done(self: Box<Self>);

    fn finish_cancelled(self: Box<Self>);
}

struct FdSlot {
    token: Token,
    waiters: Vec<(OpId, Interest)>,
    registered: Interest,
}

struct FdTable {
    by_fd: HashMap<RawFd, FdSlot>,
    by_token: HashMap<Token, RawFd>,
    next_token: usize,
}

impl FdTable {
    fn new() -> Self {
        Self {
            by_fd: HashMap::new(),
            by_token: HashMap::new(),
            next_token: 1,
        }
    }

    fn alloc_token(&mut self) -> Token {
        loop {
            let candidate = self.next_token;
            self.next_token = self.next_token.wrapping_add(1).max(1);
            let token = Token(candidate);
            if token != WAKER_TOKEN && !self.by_token.contains_key(&token) {
                return token;
            }
        }
    }

    fn combine_interests(waiters: &[(OpId, Interest)]) -> Option<Interest> {
        let mut iter = waiters.iter().map(|(_, i)| *i);
        let first = iter.next()?;
        Some(iter.fold(first, |acc, next| acc | next))
    }

    fn set_waiter(
        &mut self,
        registry: &Registry,
        op_id: OpId,
        current_fd: &mut Option<RawFd>,
        fd: RawFd,
        interest: Interest,
    ) -> io::Result<()> {
        if let Some(prev_fd) = *current_fd
            && prev_fd != fd
        {
            self.remove_waiter(registry, op_id, prev_fd);
            *current_fd = None;
        }
        if let Some(slot) = self.by_fd.get_mut(&fd) {
            if let Some(existing) = slot.waiters.iter_mut().find(|(id, _)| *id == op_id) {
                if existing.1 == interest {
                    *current_fd = Some(fd);
                    return Ok(());
                }
                existing.1 = interest;
            } else {
                slot.waiters.push((op_id, interest));
            }
            if let Some(union) = Self::combine_interests(&slot.waiters)
                && union != slot.registered
            {
                let mut source = SourceFd(&fd);
                registry.reregister(&mut source, slot.token, union)?;
                slot.registered = union;
            }
            *current_fd = Some(fd);
            return Ok(());
        }
        let token = self.alloc_token();
        let mut source = SourceFd(&fd);
        registry.register(&mut source, token, interest)?;
        self.by_token.insert(token, fd);
        self.by_fd.insert(
            fd,
            FdSlot {
                token,
                waiters: vec![(op_id, interest)],
                registered: interest,
            },
        );
        *current_fd = Some(fd);
        Ok(())
    }

    fn remove_waiter(&mut self, registry: &Registry, op_id: OpId, fd: RawFd) {
        let remove_slot = if let Some(slot) = self.by_fd.get_mut(&fd) {
            slot.waiters.retain(|(id, _)| *id != op_id);
            if let Some(union) = Self::combine_interests(&slot.waiters) {
                if union != slot.registered {
                    let mut source = SourceFd(&fd);
                    let _ = registry.reregister(&mut source, slot.token, union);
                    slot.registered = union;
                }
                false
            } else {
                true
            }
        } else {
            false
        };
        if remove_slot && let Some(slot) = self.by_fd.remove(&fd) {
            self.by_token.remove(&slot.token);
            let mut source = SourceFd(&fd);
            let _ = registry.deregister(&mut source);
        }
    }

    fn close_fd(&mut self, registry: &Registry, fd: RawFd) -> Vec<OpId> {
        let Some(slot) = self.by_fd.remove(&fd) else {
            return Vec::new();
        };
        self.by_token.remove(&slot.token);
        let mut source = SourceFd(&fd);
        let _ = registry.deregister(&mut source);
        slot.waiters.into_iter().map(|(id, _)| id).collect()
    }

    fn waiters_for_event(
        &self,
        token: Token,
        readable: bool,
        writable: bool,
        error_or_closed: bool,
        out: &mut Vec<OpId>,
    ) {
        let Some(&fd) = self.by_token.get(&token) else {
            return;
        };
        let Some(slot) = self.by_fd.get(&fd) else {
            return;
        };
        for &(op_id, interest) in &slot.waiters {
            let matched = error_or_closed
                || (readable && interest.is_readable())
                || (writable && interest.is_writable());
            if matched {
                out.push(op_id);
            }
        }
    }
}

pub(crate) struct OpReg<'a> {
    registry: Option<&'a Registry>,
    fds: &'a mut FdTable,
    op_id: OpId,
    current_fd: &'a mut Option<RawFd>,
    evicted: &'a mut Vec<OpId>,
}

impl OpReg<'_> {
    pub(crate) fn will_close_fd(&mut self, fd: RawFd) {
        if *self.current_fd == Some(fd) {
            *self.current_fd = None;
        }
        if let Some(registry) = self.registry {
            for waiter in self.fds.close_fd(registry, fd) {
                if waiter != self.op_id {
                    self.evicted.push(waiter);
                }
            }
        }
    }
}

enum ReactorCmd {
    Submit(Box<dyn ReactorOp>),
    DeregisterListener {
        listener_id: u64,
        ack: Arc<(Mutex<bool>, Condvar)>,
        keepalive: Option<Arc<dyn std::any::Any + Send + Sync>>,
    },
    Shutdown,
}

struct CmdQueue {
    cmds: VecDeque<ReactorCmd>,
    wake_pending: bool,
    stopped: bool,
    shutdown_done: bool,
}

pub(crate) struct ReactorControl {
    waker: Waker,
    queue: Mutex<CmdQueue>,
    shutdown_cvar: Condvar,
}

impl ReactorControl {
    pub(crate) fn submit(&self, op: Box<dyn ReactorOp>) {
        {
            let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            if q.stopped {
                drop(q);
                op.finish_cancelled();
                return;
            }
            q.cmds.push_back(ReactorCmd::Submit(op));
        }
        let _ = self.waker.wake();
    }

    pub(crate) fn wake(&self) {
        let should_wake = {
            let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            if q.stopped || q.wake_pending {
                false
            } else {
                q.wake_pending = true;
                true
            }
        };
        if should_wake {
            let _ = self.waker.wake();
        }
    }

    pub(crate) fn deregister_listener_sync(
        &self,
        listener_id: u64,
        keepalive: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) {
        let ack = {
            let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            if q.stopped {
                let deadline =
                    Instant::now() + Duration::from_millis(DEREGISTER_BARRIER_TIMEOUT_MS);
                while !q.shutdown_done {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    let (guard, _) = self
                        .shutdown_cvar
                        .wait_timeout(q, rem)
                        .unwrap_or_else(PoisonError::into_inner);
                    q = guard;
                }
                return;
            }
            let ack = Arc::new((Mutex::new(false), Condvar::new()));
            q.cmds.push_back(ReactorCmd::DeregisterListener {
                listener_id,
                ack: Arc::clone(&ack),
                keepalive,
            });
            ack
        };
        let _ = self.waker.wake();
        let (lock, cvar) = &*ack;
        let deadline = Instant::now() + Duration::from_millis(DEREGISTER_BARRIER_TIMEOUT_MS);
        let mut done = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !*done {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (guard, _) = cvar
                .wait_timeout(done, rem)
                .unwrap_or_else(PoisonError::into_inner);
            done = guard;
        }
    }

    fn request_shutdown(&self) {
        {
            let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            if q.stopped {
                return;
            }
            q.stopped = true;
            q.cmds.push_back(ReactorCmd::Shutdown);
        }
        let _ = self.waker.wake();
    }

    fn mark_shutdown_done(&self) {
        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        q.stopped = true;
        q.shutdown_done = true;
        for cmd in q.cmds.drain(..) {
            match cmd {
                ReactorCmd::Submit(op) => op.finish_cancelled(),
                ReactorCmd::DeregisterListener { ack, .. } => signal_ack(&ack),
                ReactorCmd::Shutdown => {}
            }
        }
        self.shutdown_cvar.notify_all();
    }
}

fn signal_ack(ack: &(Mutex<bool>, Condvar)) {
    let (lock, cvar) = ack;
    let mut done = lock.lock().unwrap_or_else(PoisonError::into_inner);
    *done = true;
    cvar.notify_all();
}

pub(crate) struct SocketReactor {
    control: Arc<ReactorControl>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl SocketReactor {
    pub(crate) fn new() -> io::Result<Self> {
        let poll = Poll::new()?;
        let waker = Waker::new(poll.registry(), WAKER_TOKEN)?;
        let control = Arc::new(ReactorControl {
            waker,
            queue: Mutex::new(CmdQueue {
                cmds: VecDeque::new(),
                wake_pending: false,
                stopped: false,
                shutdown_done: false,
            }),
            shutdown_cvar: Condvar::new(),
        });
        let worker_control = Arc::clone(&control);
        let handle = thread::Builder::new()
            .name("mo-io-reactor".to_string())
            .spawn(move || run_reactor_loop(poll, worker_control))?;
        Ok(Self {
            control,
            thread: Mutex::new(Some(handle)),
        })
    }

    pub(crate) fn control(&self) -> Arc<ReactorControl> {
        Arc::clone(&self.control)
    }

    pub(crate) fn submit(&self, op: Box<dyn ReactorOp>) {
        self.control.submit(op);
    }

    pub(crate) fn wake(&self) {
        self.control.wake();
    }
}

impl Drop for SocketReactor {
    fn drop(&mut self) {
        self.control.request_shutdown();
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

struct ActiveOp {
    op: Box<dyn ReactorOp>,
    current_fd: Option<RawFd>,
    deadline: Option<Instant>,
    queued: bool,
}

struct ReactorState {
    ops: HashMap<OpId, ActiveOp>,
    fds: FdTable,
    timers: BTreeMap<(Instant, OpId), ()>,
    ready: VecDeque<OpId>,
    next_ready: VecDeque<OpId>,
    next_op_id: u64,
}

impl ReactorState {
    fn new() -> Self {
        Self {
            ops: HashMap::new(),
            fds: FdTable::new(),
            timers: BTreeMap::new(),
            ready: VecDeque::new(),
            next_ready: VecDeque::new(),
            next_op_id: 1,
        }
    }

    fn alloc_op_id(&mut self) -> OpId {
        let id = OpId(self.next_op_id);
        self.next_op_id = self.next_op_id.wrapping_add(1).max(1);
        id
    }

    fn enqueue_now(&mut self, op_id: OpId) {
        if let Some(entry) = self.ops.get_mut(&op_id)
            && !entry.queued
        {
            entry.queued = true;
            self.ready.push_back(op_id);
        }
    }

    fn enqueue_next(&mut self, op_id: OpId) {
        if let Some(entry) = self.ops.get_mut(&op_id)
            && !entry.queued
        {
            entry.queued = true;
            self.next_ready.push_back(op_id);
        }
    }

    fn update_deadline(&mut self, op_id: OpId, old: Option<Instant>, new: Option<Instant>) {
        if old == new {
            return;
        }
        if let Some(prev) = old {
            self.timers.remove(&(prev, op_id));
        }
        if let Some(next) = new {
            self.timers.insert((next, op_id), ());
        }
    }

    fn step_op(&mut self, registry: &Registry, op_id: OpId, now: Instant) {
        let Some(mut entry) = self.ops.remove(&op_id) else {
            return;
        };
        entry.queued = false;
        let old_deadline = entry.deadline;
        let mut evicted = Vec::new();
        let status = {
            let mut reg = OpReg {
                registry: Some(registry),
                fds: &mut self.fds,
                op_id,
                current_fd: &mut entry.current_fd,
                evicted: &mut evicted,
            };
            entry.op.step(&mut reg, now)
        };
        for other_id in evicted {
            if let Some(other) = self.ops.get_mut(&other_id) {
                other.current_fd = None;
            }
            self.enqueue_now(other_id);
        }
        match status {
            StepStatus::Pending {
                fd,
                interest,
                deadline,
            } => {
                if self
                    .fds
                    .set_waiter(registry, op_id, &mut entry.current_fd, fd, interest)
                    .is_err()
                {
                    if let Some(prev_fd) = entry.current_fd.take() {
                        self.fds.remove_waiter(registry, op_id, prev_fd);
                    }
                    self.update_deadline(op_id, old_deadline, None);
                    entry.op.finish_cancelled();
                    return;
                }
                self.update_deadline(op_id, old_deadline, deadline);
                entry.deadline = deadline;
                self.ops.insert(op_id, entry);
            }
            StepStatus::Yield { deadline } => {
                if let Some(prev_fd) = entry.current_fd.take() {
                    self.fds.remove_waiter(registry, op_id, prev_fd);
                }
                self.update_deadline(op_id, old_deadline, deadline);
                entry.deadline = deadline;
                self.ops.insert(op_id, entry);
                self.enqueue_next(op_id);
            }
            StepStatus::Done => {
                if let Some(prev_fd) = entry.current_fd.take() {
                    self.fds.remove_waiter(registry, op_id, prev_fd);
                }
                self.update_deadline(op_id, old_deadline, None);
                entry.op.finish_done();
            }
        }
    }

    fn cancel_listener_ops(&mut self, registry: &Registry, listener_id: u64) {
        let matching: Vec<OpId> = self
            .ops
            .iter()
            .filter_map(|(&id, entry)| (entry.op.listener_id() == Some(listener_id)).then_some(id))
            .collect();
        for op_id in matching {
            if let Some(mut entry) = self.ops.remove(&op_id) {
                if let Some(fd) = entry.current_fd.take() {
                    self.fds.remove_waiter(registry, op_id, fd);
                }
                self.update_deadline(op_id, entry.deadline, None);
                entry.op.finish_cancelled();
            }
        }
    }

    fn wake_control_ops(&mut self) {
        let to_wake: Vec<OpId> = self
            .ops
            .iter()
            .filter_map(|(&id, entry)| entry.op.should_wake_on_control().then_some(id))
            .collect();
        for op_id in to_wake {
            self.enqueue_now(op_id);
        }
    }

    fn fire_expired_timers(&mut self, now: Instant) {
        while let Some(&(dl, op_id)) = self.timers.keys().next() {
            if dl > now {
                break;
            }
            self.timers.remove(&(dl, op_id));
            if let Some(entry) = self.ops.get_mut(&op_id)
                && entry.deadline == Some(dl)
            {
                entry.deadline = None;
            }
            self.enqueue_now(op_id);
        }
    }

    fn next_poll_timeout(&self) -> Option<Duration> {
        if !self.ready.is_empty() || !self.next_ready.is_empty() {
            return Some(Duration::ZERO);
        }
        self.timers
            .keys()
            .next()
            .map(|&(dl, _)| dl.saturating_duration_since(Instant::now()))
    }

    fn cancel_all(&mut self, registry: &Registry) {
        let all: Vec<(OpId, ActiveOp)> = self.ops.drain().collect();
        self.timers.clear();
        self.ready.clear();
        self.next_ready.clear();
        for (op_id, mut entry) in all {
            if let Some(fd) = entry.current_fd.take() {
                self.fds.remove_waiter(registry, op_id, fd);
            }
            entry.op.finish_cancelled();
        }
    }
}

fn run_reactor_loop(mut poll: Poll, control: Arc<ReactorControl>) {
    let mut state = ReactorState::new();
    let mut events = Events::with_capacity(EVENTS_CAPACITY);
    let mut pending_cmds = VecDeque::new();
    let mut matched_ops = Vec::new();

    'reactor: loop {
        let timeout = state.next_poll_timeout();
        if let Err(err) = poll.poll(&mut events, timeout)
            && err.kind() != io::ErrorKind::Interrupted
        {
            break;
        }
        let now = Instant::now();

        let (wake_control, should_stop) = {
            let mut q = control.queue.lock().unwrap_or_else(PoisonError::into_inner);
            pending_cmds.append(&mut q.cmds);
            let wake_control = std::mem::take(&mut q.wake_pending);
            (wake_control, q.stopped)
        };

        while let Some(cmd) = pending_cmds.pop_front() {
            match cmd {
                ReactorCmd::Submit(op) => {
                    let op_id = state.alloc_op_id();
                    state.ops.insert(
                        op_id,
                        ActiveOp {
                            op,
                            current_fd: None,
                            deadline: None,
                            queued: false,
                        },
                    );
                    state.enqueue_now(op_id);
                }
                ReactorCmd::DeregisterListener {
                    listener_id,
                    ack,
                    keepalive,
                } => {
                    state.cancel_listener_ops(poll.registry(), listener_id);
                    drop(keepalive);
                    signal_ack(&ack);
                }
                ReactorCmd::Shutdown => {
                    break 'reactor;
                }
            }
        }
        if should_stop {
            break 'reactor;
        }

        if wake_control {
            state.wake_control_ops();
        }

        matched_ops.clear();
        for event in &events {
            if event.token() == WAKER_TOKEN {
                continue;
            }
            let error_or_closed =
                event.is_error() || event.is_read_closed() || event.is_write_closed();
            state.fds.waiters_for_event(
                event.token(),
                event.is_readable(),
                event.is_writable(),
                error_or_closed,
                &mut matched_ops,
            );
        }
        for op_id in matched_ops.drain(..) {
            state.enqueue_now(op_id);
        }

        while let Some(op_id) = state.next_ready.pop_front() {
            state.ready.push_back(op_id);
        }
        state.fire_expired_timers(now);

        while let Some(op_id) = state.ready.pop_front() {
            state.step_op(poll.registry(), op_id, now);
        }
    }

    for cmd in pending_cmds.drain(..) {
        match cmd {
            ReactorCmd::Submit(op) => op.finish_cancelled(),
            ReactorCmd::DeregisterListener { ack, .. } => signal_ack(&ack),
            ReactorCmd::Shutdown => {}
        }
    }
    state.cancel_all(poll.registry());
    control.mark_shutdown_done();
}

pub(crate) fn run_op_sync(
    mut op: Box<dyn ReactorOp>,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    let mut poll: Option<Poll> = None;
    let mut events = Events::with_capacity(8);
    let mut fds = FdTable::new();
    let mut current_fd: Option<RawFd> = None;
    let mut evicted = Vec::new();
    let op_id = OpId(1);

    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            if let Some(fd) = current_fd.take()
                && let Some(p) = poll.as_ref()
            {
                fds.remove_waiter(p.registry(), op_id, fd);
            }
            op.finish_cancelled();
            return Ok(());
        }
        let now = Instant::now();
        let status = {
            let mut reg = OpReg {
                registry: poll.as_ref().map(Poll::registry),
                fds: &mut fds,
                op_id,
                current_fd: &mut current_fd,
                evicted: &mut evicted,
            };
            op.step(&mut reg, now)
        };
        evicted.clear();
        match status {
            StepStatus::Done => {
                if let Some(fd) = current_fd.take()
                    && let Some(p) = poll.as_ref()
                {
                    fds.remove_waiter(p.registry(), op_id, fd);
                }
                op.finish_done();
                return Ok(());
            }
            StepStatus::Yield { .. } => continue,
            StepStatus::Pending {
                fd,
                interest,
                deadline,
            } => {
                let p = match poll.as_mut() {
                    Some(p) => p,
                    None => poll.insert(Poll::new()?),
                };
                if fds
                    .set_waiter(p.registry(), op_id, &mut current_fd, fd, interest)
                    .is_err()
                {
                    if let Some(prev) = current_fd.take() {
                        fds.remove_waiter(p.registry(), op_id, prev);
                    }
                    op.finish_cancelled();
                    return Ok(());
                }
                let base_wait = deadline.map(|dl| dl.saturating_duration_since(Instant::now()));
                let wait = if cancel.is_some() || op.should_wake_on_control() {
                    let cap = Duration::from_millis(SYNC_CONTROL_POLL_MS);
                    Some(base_wait.map_or(cap, |w| w.min(cap)))
                } else {
                    base_wait
                };
                if let Err(err) = p.poll(&mut events, wait)
                    && err.kind() != io::ErrorKind::Interrupted
                {
                    if let Some(prev) = current_fd.take() {
                        fds.remove_waiter(p.registry(), op_id, prev);
                    }
                    op.finish_cancelled();
                    return Err(err);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsRawFd;
    use std::sync::mpsc;

    struct EchoOp {
        stream: TcpStream,
        buf: Vec<u8>,
        write_pos: usize,
        reading: bool,
        deadline: Instant,
        cancel: Arc<AtomicBool>,
        done_tx: Option<mpsc::Sender<Result<usize, &'static str>>>,
        outcome: Option<Result<usize, &'static str>>,
    }

    impl ReactorOp for EchoOp {
        fn step(&mut self, reg: &mut OpReg<'_>, now: Instant) -> StepStatus {
            if self.cancel.load(Ordering::Acquire) {
                reg.will_close_fd(self.stream.as_raw_fd());
                self.outcome = Some(Err("cancelled"));
                return StepStatus::Done;
            }
            if now >= self.deadline {
                reg.will_close_fd(self.stream.as_raw_fd());
                self.outcome = Some(Err("timed_out"));
                return StepStatus::Done;
            }
            if self.reading {
                let mut tmp = [0u8; 256];
                loop {
                    match self.stream.read(&mut tmp) {
                        Ok(0) => {
                            self.reading = false;
                            break;
                        }
                        Ok(n) => {
                            self.buf.extend_from_slice(&tmp[..n]);
                            if self.buf.ends_with(b"\n") {
                                self.reading = false;
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            return StepStatus::Pending {
                                fd: self.stream.as_raw_fd(),
                                interest: Interest::READABLE,
                                deadline: Some(self.deadline),
                            };
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            reg.will_close_fd(self.stream.as_raw_fd());
                            self.outcome = Some(Err("io"));
                            return StepStatus::Done;
                        }
                    }
                }
            }
            while self.write_pos < self.buf.len() {
                match self.stream.write(&self.buf[self.write_pos..]) {
                    Ok(0) => {
                        reg.will_close_fd(self.stream.as_raw_fd());
                        self.outcome = Some(Err("eof"));
                        return StepStatus::Done;
                    }
                    Ok(n) => self.write_pos += n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        return StepStatus::Pending {
                            fd: self.stream.as_raw_fd(),
                            interest: Interest::WRITABLE,
                            deadline: Some(self.deadline),
                        };
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        reg.will_close_fd(self.stream.as_raw_fd());
                        self.outcome = Some(Err("io"));
                        return StepStatus::Done;
                    }
                }
            }
            self.outcome = Some(Ok(self.buf.len()));
            StepStatus::Done
        }

        fn should_wake_on_control(&self) -> bool {
            self.cancel.load(Ordering::Acquire)
        }

        fn finish_done(mut self: Box<Self>) {
            if let Some(tx) = self.done_tx.take() {
                let _ = tx.send(self.outcome.unwrap_or(Err("missing")));
            }
        }

        fn finish_cancelled(mut self: Box<Self>) {
            if let Some(tx) = self.done_tx.take() {
                let _ = tx.send(Err("cancelled"));
            }
        }
    }

    #[test]
    fn reactor_handles_concurrent_nonblocking_echo_and_timers() {
        let reactor = SocketReactor::new().expect("spawn reactor");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");

        let mut clients = Vec::new();
        let mut rxs = Vec::new();
        for i in 0..16u32 {
            let client = TcpStream::connect(addr).expect("connect");
            let (server, _) = listener.accept().expect("accept");
            server.set_nonblocking(true).expect("nonblocking");
            let (tx, rx) = mpsc::channel();
            reactor.submit(Box::new(EchoOp {
                stream: server,
                buf: Vec::new(),
                write_pos: 0,
                reading: true,
                deadline: Instant::now() + Duration::from_secs(5),
                cancel: Arc::new(AtomicBool::new(false)),
                done_tx: Some(tx),
                outcome: None,
            }));
            clients.push((i, client));
            rxs.push(rx);
        }

        for (i, client) in &mut clients {
            let msg = format!("hello-{i}\n");
            client.write_all(msg.as_bytes()).expect("write");
            let mut reply = vec![0u8; msg.len()];
            client.read_exact(&mut reply).expect("read");
            assert_eq!(reply, msg.as_bytes());
        }
        for rx in rxs {
            let res = rx.recv_timeout(Duration::from_secs(2)).expect("done");
            assert!(res.is_ok(), "{res:?}");
        }

        let slow_client = TcpStream::connect(addr).expect("connect slow");
        let (slow_server, _) = listener.accept().expect("accept slow");
        slow_server.set_nonblocking(true).expect("nonblocking");
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        reactor.submit(Box::new(EchoOp {
            stream: slow_server,
            buf: Vec::new(),
            write_pos: 0,
            reading: true,
            deadline: started + Duration::from_millis(80),
            cancel: Arc::new(AtomicBool::new(false)),
            done_tx: Some(tx),
            outcome: None,
        }));
        let res = rx.recv_timeout(Duration::from_secs(2)).expect("timeout");
        assert_eq!(res, Err("timed_out"));
        assert!(started.elapsed() >= Duration::from_millis(60));
        drop(slow_client);
    }

    #[test]
    fn reactor_wakes_immediately_on_cancel_and_deregister_barrier() {
        let reactor = SocketReactor::new().expect("spawn reactor");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");

        let client = TcpStream::connect(addr).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        server.set_nonblocking(true).expect("nonblocking");
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        reactor.submit(Box::new(EchoOp {
            stream: server,
            buf: Vec::new(),
            write_pos: 0,
            reading: true,
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: Arc::clone(&cancel),
            done_tx: Some(tx),
            outcome: None,
        }));
        thread::sleep(Duration::from_millis(20));

        let t0 = Instant::now();
        cancel.store(true, Ordering::Release);
        reactor.wake();
        let res = rx.recv_timeout(Duration::from_millis(500)).expect("cancel");
        assert_eq!(res, Err("cancelled"));
        assert!(t0.elapsed() < Duration::from_millis(250));
        drop(client);

        let control = reactor.control();
        control.deregister_listener_sync(42, None);
        drop(reactor);
    }

    struct SharedFdWaiter {
        stream: Arc<Mutex<Option<TcpStream>>>,
        interest: Interest,
        close_on_wake: bool,
        deadline: Instant,
        tx: Option<mpsc::Sender<&'static str>>,
        outcome: Option<&'static str>,
    }

    impl ReactorOp for SharedFdWaiter {
        fn step(&mut self, reg: &mut OpReg<'_>, now: Instant) -> StepStatus {
            let mut guard = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(sock) = guard.as_mut() else {
                self.outcome = Some("observed_close");
                return StepStatus::Done;
            };
            if now >= self.deadline {
                self.outcome = Some("timed_out");
                return StepStatus::Done;
            }
            if self.interest.is_readable() {
                let mut b = [0u8; 8];
                match sock.read(&mut b) {
                    Ok(0) => {
                        if self.close_on_wake {
                            reg.will_close_fd(sock.as_raw_fd());
                            *guard = None;
                        }
                        self.outcome = Some("eof");
                        StepStatus::Done
                    }
                    Ok(_) => {
                        if self.close_on_wake {
                            reg.will_close_fd(sock.as_raw_fd());
                            *guard = None;
                        }
                        self.outcome = Some("read");
                        StepStatus::Done
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => StepStatus::Pending {
                        fd: sock.as_raw_fd(),
                        interest: Interest::READABLE,
                        deadline: Some(self.deadline),
                    },
                    Err(_) => {
                        self.outcome = Some("err");
                        StepStatus::Done
                    }
                }
            } else {
                StepStatus::Pending {
                    fd: sock.as_raw_fd(),
                    interest: Interest::WRITABLE,
                    deadline: Some(self.deadline),
                }
            }
        }

        fn finish_done(mut self: Box<Self>) {
            if let Some(tx) = self.tx.take() {
                let _ = tx.send(self.outcome.unwrap_or("missing"));
            }
        }

        fn finish_cancelled(mut self: Box<Self>) {
            if let Some(tx) = self.tx.take() {
                let _ = tx.send("cancelled");
            }
        }
    }

    #[test]
    fn reactor_supports_multiple_waiters_on_same_fd_and_evicts_on_close() {
        let reactor = SocketReactor::new().expect("spawn reactor");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");

        let mut client = TcpStream::connect(addr).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        server.set_nonblocking(true).expect("nonblocking");
        let shared = Arc::new(Mutex::new(Some(server)));

        let (tx_a, rx_a) = mpsc::channel();
        let (tx_b, rx_b) = mpsc::channel();
        let dl = Instant::now() + Duration::from_secs(5);
        reactor.submit(Box::new(SharedFdWaiter {
            stream: Arc::clone(&shared),
            interest: Interest::READABLE,
            close_on_wake: true,
            deadline: dl,
            tx: Some(tx_a),
            outcome: None,
        }));
        reactor.submit(Box::new(SharedFdWaiter {
            stream: Arc::clone(&shared),
            interest: Interest::READABLE,
            close_on_wake: false,
            deadline: dl,
            tx: Some(tx_b),
            outcome: None,
        }));

        thread::sleep(Duration::from_millis(20));
        client.write_all(b"x").expect("write");

        let a = rx_a.recv_timeout(Duration::from_secs(2)).expect("a");
        let b = rx_b.recv_timeout(Duration::from_secs(2)).expect("b");
        assert_eq!(a, "read");
        assert_eq!(b, "observed_close");
        drop(client);
    }
}
