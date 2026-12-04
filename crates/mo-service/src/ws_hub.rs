#![forbid(unsafe_code)]

//! Bounded full-duplex WebSocket session pool (`ws_sessions`) for `mo serve`.
//!
//! Design invariants:
//! - Strictly separated from HTTP keep-alive (`keepalive_conns`) and SSE (`sse_clients`),
//!   bounded by `MO_LIMIT_API_WS_CLIENTS` (returning HTTP `503` when full).
//! - Stores each upgraded stream in `Arc<Mutex<ClientStream>>` registered via `AsFd`/`AsRawFd`
//!   in `rustix::event::poll` so TLS (`wss://`) and plaintext (`ws://`) WebSockets run
//!   full-duplex without `TcpStream::try_clone()`.
//! - Enforces 15s keepalive `PING` frames and 45s (`MO_LIMIT_API_WS_IDLE_US`) `PING`/`PONG`
//!   liveness eviction, supports RFC 6455 text/binary/fragmented frames, and serializes
//!   per-socket `on_connect` -> message -> `on_close` dispatches across the worker pool.

use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mo_def::limits::{
    MO_LIMIT_API_SSE_CLIENT_QUEUE, MO_LIMIT_API_SSE_KEEPALIVE_US,
    MO_LIMIT_API_SSE_PUBLISH_PER_RESPONSE, MO_LIMIT_API_WRITE_US, MO_LIMIT_API_WS_CLIENTS,
    MO_LIMIT_API_WS_IDLE_US, MO_LIMIT_API_WS_MESSAGE_BYTES,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;

use crate::client_stream::ClientStream;
use crate::sse_broker::{SsePublishSpec, drain_wake_pipe, make_wake_pipe};
use crate::websocket::{
    BINARY, MAX_MESSAGE, PING, PONG, Step, TEXT, WebSocketFramer, close_frame, frame,
};

const MAX_WS_WRITE_BUF_BYTES: usize = (MO_LIMIT_API_WS_MESSAGE_BYTES as usize) * 8;

/// Work item emitted by [`WsHub`] for execution on [`crate::api_server::WorkerPool`].
pub(crate) enum WsWorkerTask {
    Message {
        ws_id: u64,
        to: String,
        headers: Vec<(String, String)>,
        payload: Vec<u8>,
        is_binary: bool,
    },
    Close {
        ws_id: u64,
        path: String,
        headers: Vec<(String, String)>,
        code: u16,
    },
}

/// Callback invoked by [`WsHub`] to hand a task to the HTTP worker pool without blocking `poll()`.
pub(crate) type WsTaskSink = Arc<dyn Fn(WsWorkerTask) + Send + Sync>;

/// RAII capacity reservation held across `101 Switching Protocols` handshake flush.
pub(crate) struct WsReservation {
    state: Arc<Mutex<WsHubState>>,
    committed: bool,
}

impl Drop for WsReservation {
    fn drop(&mut self) {
        if !self.committed {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.reserved = st.reserved.saturating_sub(1);
        }
    }
}

struct WsMailbox {
    topics: Vec<String>,
    to: String,
    headers: Vec<(String, String)>,
    on_close: Option<String>,
    out_queue: VecDeque<Vec<u8>>,
    pending_msgs: VecDeque<(Vec<u8>, bool)>,
    busy: bool,
    closing: bool,
    closed: bool,
    disconnected: Option<u16>,
    force_close_code: Option<u16>,
}

struct NewWsSession {
    id: u64,
    stream: Arc<Mutex<ClientStream>>,
    initial_trailing: Vec<u8>,
}

struct WsHubState {
    next_id: u64,
    reserved: usize,
    capacity: usize,
    stopping: bool,
    mailboxes: HashMap<u64, WsMailbox>,
    new_sessions: Vec<NewWsSession>,
}

impl WsHubState {
    fn new(capacity: usize) -> Self {
        Self {
            next_id: 1,
            reserved: 0,
            capacity: capacity.max(1),
            stopping: false,
            mailboxes: HashMap::new(),
            new_sessions: Vec::new(),
        }
    }

    // A slot stays reserved until its last message and close hook have both finished.
    // Thus at most one task per reserved slot can be handed to the worker queue.
    fn next_dispatch(&mut self, ws_id: u64) -> Option<WsWorkerTask> {
        let mb = self.mailboxes.get_mut(&ws_id)?;
        if let Some((payload, is_binary)) = mb.pending_msgs.pop_front() {
            mb.busy = true;
            return Some(WsWorkerTask::Message {
                ws_id,
                to: mb.to.clone(),
                headers: mb.headers.clone(),
                payload,
                is_binary,
            });
        }
        mb.busy = false;
        if let Some(code) = mb.disconnected {
            if let Some(path) = mb.on_close.take() {
                mb.busy = true;
                return Some(WsWorkerTask::Close {
                    ws_id,
                    path,
                    headers: std::mem::take(&mut mb.headers),
                    code,
                });
            }
            self.mailboxes.remove(&ws_id);
        }
        None
    }

    fn disconnect(&mut self, ws_id: u64, code: u16) -> Option<WsWorkerTask> {
        let mb = self.mailboxes.get_mut(&ws_id)?;
        mb.disconnected = Some(code);
        mb.closing = true;
        mb.out_queue.clear();
        if mb.busy {
            None
        } else {
            self.next_dispatch(ws_id)
        }
    }
}

/// Dedicated bounded manager for all active WebSocket connections (`ws_sessions`).
pub(crate) struct WsHub {
    state: Arc<Mutex<WsHubState>>,
    wake_write: OwnedFd,
    driver: Mutex<Option<JoinHandle<()>>>,
}

impl WsHub {
    pub(crate) fn default_hub(task_sink: WsTaskSink) -> std::io::Result<Self> {
        Self::with_limits(
            Duration::from_micros(MO_LIMIT_API_SSE_KEEPALIVE_US),
            Duration::from_micros(MO_LIMIT_API_WS_IDLE_US),
            MO_LIMIT_API_WS_CLIENTS as usize,
            task_sink,
        )
    }

    fn with_limits(
        keepalive_interval: Duration,
        idle_timeout: Duration,
        capacity: usize,
        task_sink: WsTaskSink,
    ) -> std::io::Result<Self> {
        let (wake_read, wake_write) = make_wake_pipe()?;
        let state = Arc::new(Mutex::new(WsHubState::new(capacity)));
        let thread_state = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("mo-api-ws".to_string())
            .stack_size(2 << 20)
            .spawn(move || {
                ws_driver_loop(
                    thread_state,
                    wake_read,
                    keepalive_interval,
                    idle_timeout,
                    task_sink,
                );
            })?;
        Ok(Self {
            state,
            wake_write,
            driver: Mutex::new(Some(handle)),
        })
    }

    fn wake(&self) {
        let _ = rustix::io::write(&self.wake_write, &[1u8]);
    }

    /// Reserves one slot in `ws_sessions`, returning `None` if at capacity or shutting down.
    pub(crate) fn try_reserve(&self) -> Option<WsReservation> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.stopping || st.mailboxes.len() + st.reserved >= st.capacity {
            return None;
        }
        st.reserved += 1;
        Some(WsReservation {
            state: Arc::clone(&self.state),
            committed: false,
        })
    }

    /// Activates an upgraded WebSocket session after the HTTP `101` handshake was sent.
    #[expect(
        clippy::too_many_arguments,
        reason = "registers all validated WebSocket upgrade metadata atomically"
    )]
    pub(crate) fn activate(
        &self,
        mut reservation: WsReservation,
        stream: ClientStream,
        topics: Vec<String>,
        to: String,
        headers: Vec<(String, String)>,
        has_on_connect: bool,
        on_close: Option<String>,
        initial_trailing: Vec<u8>,
    ) -> Option<u64> {
        let _ = stream.set_nonblocking(true);
        let _ = stream.set_nodelay(true);
        let shared = Arc::new(Mutex::new(stream));
        let ws_id;
        {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.stopping {
                return None;
            }
            st.reserved = st.reserved.saturating_sub(1);
            reservation.committed = true;
            ws_id = st.next_id;
            st.next_id = st.next_id.saturating_add(1);
            st.mailboxes.insert(
                ws_id,
                WsMailbox {
                    topics,
                    to,
                    headers,
                    on_close,
                    out_queue: VecDeque::new(),
                    pending_msgs: VecDeque::new(),
                    busy: has_on_connect,
                    closing: false,
                    closed: false,
                    disconnected: None,
                    force_close_code: None,
                },
            );
            st.new_sessions.push(NewWsSession {
                id: ws_id,
                stream: shared,
                initial_trailing,
            });
        }
        self.wake();
        Some(ws_id)
    }

    /// Completes `on_connect` (or an inbound message) on `ws_id`, queuing an optional reply
    /// frame and returning the next queued inbound message on this socket (if any).
    pub(crate) fn finish_dispatch(
        &self,
        ws_id: u64,
        reply_frame: Option<Vec<u8>>,
        close_code_opt: Option<u16>,
    ) -> Option<WsWorkerTask> {
        let next_task = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mb = st.mailboxes.get_mut(&ws_id)?;
            if !mb.closed && !mb.closing {
                if let Some(code) = close_code_opt {
                    mb.out_queue.push_back(close_frame(code));
                    mb.closing = true;
                    mb.force_close_code = Some(code);
                    mb.pending_msgs.clear();
                } else if let Some(frame_bytes) = reply_frame {
                    if mb.out_queue.len() < MO_LIMIT_API_SSE_CLIENT_QUEUE as usize {
                        mb.out_queue.push_back(frame_bytes);
                    } else {
                        mb.closed = true;
                    }
                }
            }
            st.next_dispatch(ws_id)
        };
        self.wake();
        next_task
    }

    pub(crate) fn finish_close(&self, ws_id: u64) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mailboxes
            .remove(&ws_id);
    }

    /// Broadcasts `events` as `OP_TEXT` WebSocket frames to all matching `ws_sessions`.
    pub(crate) fn publish(&self, events: &[SsePublishSpec]) {
        if events.is_empty() {
            return;
        }
        let mut woke_any = false;
        {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.stopping {
                return;
            }
            for ev in events
                .iter()
                .take(MO_LIMIT_API_SSE_PUBLISH_PER_RESPONSE as usize)
            {
                let ws_frame = frame(TEXT, ev.data.as_bytes());
                for mb in st.mailboxes.values_mut() {
                    if !mb.closed && !mb.closing && mb.topics.iter().any(|t| t == &ev.topic) {
                        if mb.out_queue.len() < MO_LIMIT_API_SSE_CLIENT_QUEUE as usize {
                            mb.out_queue.push_back(ws_frame.clone());
                        } else {
                            mb.closed = true;
                        }
                        woke_any = true;
                    }
                }
            }
        }
        if woke_any {
            self.wake();
        }
    }

    /// Returns the count of active WebSocket sessions in `ws_sessions`.
    pub(crate) fn active_client_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mailboxes
            .len()
    }

    /// Gracefully shuts down all open WebSocket sessions and joins `mo-api-ws`.
    pub(crate) fn shutdown(&self) {
        {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.stopping = true;
        }
        self.wake();
        let handle = self
            .driver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }
}

impl Drop for WsHub {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Encodes a WebSocket response body as either `OP_BINARY` (`application/octet-stream`) or
/// `OP_TEXT`, returning `None` if `body` is empty and `Err(1011)` if larger than `MAX_MESSAGE`.
pub(crate) fn encode_reply_frame(
    content_type: Option<&str>,
    body: &[u8],
) -> Result<Option<Vec<u8>>, u16> {
    if body.is_empty() {
        return Ok(None);
    }
    if body.len() > MAX_MESSAGE {
        return Err(1011);
    }
    let opcode = if crate::websocket::is_binary_content_type(content_type)
        || std::str::from_utf8(body).is_err()
    {
        BINARY
    } else {
        TEXT
    };
    Ok(Some(frame(opcode, body)))
}

struct ActiveWs {
    id: u64,
    stream: Arc<Mutex<ClientStream>>,
    framer: WebSocketFramer,
    in_buf: Vec<u8>,
    out_buf: Vec<u8>,
    out_offset: usize,
    last_ping_tx: Instant,
    last_rx: Instant,
    closing: bool,
    close_deadline: Option<Instant>,
    close_code: u16,
    dead: bool,
}

fn flush_ws_stream(active: &mut ActiveWs) {
    if active.dead {
        return;
    }
    let mut guard = active
        .stream
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if active.out_offset >= active.out_buf.len() {
        match guard.flush_nonblocking() {
            Ok(_) => return,
            Err(_) => {
                if !active.closing {
                    active.close_code = 1006;
                }
                active.dead = true;
                return;
            }
        }
    }
    while !active.dead && active.out_offset < active.out_buf.len() {
        match guard.write_nonblocking(&active.out_buf[active.out_offset..]) {
            Ok(0) => {
                if !active.closing {
                    active.close_code = 1006;
                }
                active.dead = true;
            }
            Ok(n) => {
                active.out_offset += n;
                if active.out_offset >= active.out_buf.len() {
                    active.out_buf.clear();
                    active.out_offset = 0;
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(_) => {
                if !active.closing {
                    active.close_code = 1006;
                }
                active.dead = true;
            }
        }
    }
}

fn step_inbound_frames(
    active: &mut ActiveWs,
    state: &Arc<Mutex<WsHubState>>,
    task_sink: &WsTaskSink,
    saw_eof: bool,
) {
    let mut newly_enqueued: Vec<(Vec<u8>, bool)> = Vec::new();
    let mut pongs_to_send: Vec<Vec<u8>> = Vec::new();

    while !active.closing && !active.dead {
        let Some(step) = active.framer.step(&mut active.in_buf) else {
            break;
        };
        active.last_rx = Instant::now();
        match step {
            Step::Nothing | Step::Pong => {}
            Step::Ping(payload) => pongs_to_send.push(frame(PONG, &payload)),
            Step::Close {
                reply_code,
                hook_code,
                ..
            } => {
                pongs_to_send.push(close_frame(reply_code));
                active.closing = true;
                active.close_code = hook_code;
                break;
            }
            Step::Message { payload, is_binary } => {
                newly_enqueued.push((payload, is_binary));
            }
        }
    }

    if active.closing || !pongs_to_send.is_empty() || !newly_enqueued.is_empty() {
        let mut dispatch_task: Option<WsWorkerTask> = None;
        {
            let mut st = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(mb) = st.mailboxes.get_mut(&active.id) {
                for f in pongs_to_send {
                    if mb.out_queue.len() < MO_LIMIT_API_SSE_CLIENT_QUEUE as usize {
                        mb.out_queue.push_back(f);
                    }
                }
                mb.closing |= active.closing;
                for msg in newly_enqueued {
                    if mb.pending_msgs.len() < MO_LIMIT_API_SSE_CLIENT_QUEUE as usize {
                        mb.pending_msgs.push_back(msg);
                    } else {
                        mb.closed = true;
                        active.dead = true;
                        active.close_code = 1008;
                        break;
                    }
                }
                if !mb.busy {
                    dispatch_task = st.next_dispatch(active.id);
                }
            } else {
                active.dead = true;
            }
        }
        if let Some(task) = dispatch_task {
            task_sink(task);
        }
    }

    if saw_eof && !active.closing {
        active.close_code = 1006;
        active.dead = true;
    }
}

fn ws_driver_loop(
    state: Arc<Mutex<WsHubState>>,
    wake_read: OwnedFd,
    keepalive_interval: Duration,
    idle_timeout: Duration,
    task_sink: WsTaskSink,
) {
    let ping_frame = frame(PING, &[]);
    let going_away = close_frame(1001);
    let mut active: Vec<ActiveWs> = Vec::new();

    loop {
        let mut any_dead = false;
        let mut newly_added: Vec<usize> = Vec::new();

        {
            let mut st = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.stopping {
                let mut close_hooks = Vec::new();
                let mut sessions = Vec::new();
                for a in &active {
                    let mut g = a
                        .stream
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if a.out_offset == a.out_buf.len() {
                        let _ = g.write_nonblocking(&going_away);
                        let _ = g.flush_nonblocking();
                    }
                    g.shutdown_both();
                    sessions.push(a.id);
                }
                for mut pending in st.new_sessions.drain(..) {
                    if let Some(stream) = Arc::get_mut(&mut pending.stream) {
                        let stream = stream
                            .get_mut()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let _ = stream.write_nonblocking(&going_away);
                        stream.shutdown_both();
                    }
                    sessions.push(pending.id);
                }
                for id in sessions {
                    if let Some(hook) = st.disconnect(id, 1001) {
                        close_hooks.push(hook);
                    }
                }
                drop(st);
                active.clear();
                for hook in close_hooks {
                    task_sink(hook);
                }
                return;
            }

            let now = Instant::now();
            for nws in st.new_sessions.drain(..) {
                let idx = active.len();
                let has_trailing = !nws.initial_trailing.is_empty();
                active.push(ActiveWs {
                    id: nws.id,
                    stream: nws.stream,
                    framer: WebSocketFramer::default(),
                    in_buf: nws.initial_trailing,
                    out_buf: Vec::new(),
                    out_offset: 0,
                    last_ping_tx: now,
                    last_rx: now,
                    closing: false,
                    close_deadline: None,
                    close_code: 1000,
                    dead: false,
                });
                if has_trailing {
                    newly_added.push(idx);
                }
            }

            for a in &mut active {
                if let Some(mb) = st.mailboxes.get_mut(&a.id) {
                    if mb.closed {
                        a.dead = true;
                        a.close_code = mb.force_close_code.unwrap_or(1006);
                        continue;
                    }
                    if mb.closing {
                        a.closing = true;
                        if let Some(code) = mb.force_close_code {
                            a.close_code = code;
                        }
                    }
                    if !mb.out_queue.is_empty() {
                        if a.out_offset >= a.out_buf.len() {
                            a.out_buf.clear();
                            a.out_offset = 0;
                        } else if a.out_offset > 0
                            && a.out_buf.len() > (MO_LIMIT_API_WS_MESSAGE_BYTES as usize) * 4
                        {
                            a.out_buf.drain(..a.out_offset);
                            a.out_offset = 0;
                        }
                        while let Some(chunk) = mb.out_queue.pop_front() {
                            let pending = a.out_buf.len().saturating_sub(a.out_offset);
                            if pending.saturating_add(chunk.len()) > MAX_WS_WRITE_BUF_BYTES {
                                mb.closed = true;
                                a.dead = true;
                                a.close_code = 1008;
                                break;
                            }
                            a.out_buf.extend_from_slice(&chunk);
                        }
                    }
                } else {
                    a.dead = true;
                }
            }
        }

        for idx in newly_added {
            if idx < active.len() {
                step_inbound_frames(&mut active[idx], &state, &task_sink, false);
            }
        }

        let now = Instant::now();
        for a in &mut active {
            if !a.dead && !a.closing && now.saturating_duration_since(a.last_rx) >= idle_timeout {
                a.closing = true;
                a.close_code = 1001;
                if a.out_offset >= a.out_buf.len() {
                    a.out_buf.clear();
                    a.out_offset = 0;
                }
                a.out_buf.extend_from_slice(&going_away);
            } else if !a.dead
                && !a.closing
                && now.saturating_duration_since(a.last_ping_tx) >= keepalive_interval
                && a.out_buf.len().saturating_sub(a.out_offset) + ping_frame.len()
                    <= MAX_WS_WRITE_BUF_BYTES
            {
                a.out_buf.extend_from_slice(&ping_frame);
                a.last_ping_tx = now;
            }
            if a.closing {
                let deadline = *a
                    .close_deadline
                    .get_or_insert_with(|| now + Duration::from_micros(MO_LIMIT_API_WRITE_US));
                if now >= deadline {
                    a.dead = true;
                }
                let mut st = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(mb) = st.mailboxes.get_mut(&a.id) {
                    mb.closing = true;
                }
            }
            flush_ws_stream(a);
            if a.closing && a.out_offset >= a.out_buf.len() {
                let wants_w = a
                    .stream
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .wants_write();
                if !wants_w {
                    a.dead = true;
                }
            }
            if a.dead {
                any_dead = true;
            }
        }

        if any_dead {
            cleanup_dead_ws(&mut active, &state, &task_sink);
        }

        let poll_wait = if active.is_empty() {
            Duration::from_millis(250)
        } else {
            let mut min_wait = Duration::from_millis(250);
            let now_for_wait = Instant::now();
            for a in &active {
                let wants_w = a
                    .stream
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .wants_write();
                if a.out_offset < a.out_buf.len() || wants_w {
                    min_wait = Duration::from_millis(10);
                    break;
                }
                let ping_rem = keepalive_interval
                    .saturating_sub(now_for_wait.saturating_duration_since(a.last_ping_tx));
                let idle_rem =
                    idle_timeout.saturating_sub(now_for_wait.saturating_duration_since(a.last_rx));
                min_wait = min_wait.min(ping_rem).min(idle_rem);
            }
            min_wait.clamp(Duration::from_millis(10), Duration::from_millis(250))
        };

        let mut ready_events: Vec<(usize, PollFlags)> = Vec::new();
        let wake_ready = {
            let mut guards: Vec<MutexGuard<'_, ClientStream>> = active
                .iter()
                .map(|a| {
                    a.stream
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                })
                .collect();
            let buffered: Vec<_> = guards
                .iter_mut()
                .zip(&active)
                .map(|(g, a)| !a.closing && g.has_plaintext())
                .collect();
            let mut pfds: Vec<PollFd<'_>> = Vec::with_capacity(1 + guards.len());
            pfds.push(PollFd::from_borrowed_fd(wake_read.as_fd(), PollFlags::IN));
            for (idx, g) in guards.iter().enumerate() {
                let _raw = g.as_raw_fd();
                let mut flags = if active[idx].closing {
                    PollFlags::empty()
                } else {
                    PollFlags::IN
                };
                if active[idx].out_offset < active[idx].out_buf.len() || g.wants_write() {
                    flags |= PollFlags::OUT;
                }
                pfds.push(PollFd::from_borrowed_fd(g.as_fd(), flags));
            }
            let wait_us = if buffered.iter().any(|&ready| ready) {
                0
            } else {
                poll_wait.as_micros() as u64
            };
            let ts = Timespec {
                tv_sec: (wait_us / 1_000_000) as i64,
                tv_nsec: ((wait_us % 1_000_000) * 1_000) as i64,
            };
            match poll(&mut pfds, Some(&ts)) {
                Ok(_) => {
                    let wr = pfds[0].revents().contains(PollFlags::IN);
                    for (idx, pfd) in pfds.iter().enumerate().skip(1) {
                        let mut rev = pfd.revents();
                        if buffered[idx - 1] {
                            rev |= PollFlags::IN;
                        }
                        if !rev.is_empty() {
                            ready_events.push((idx - 1, rev));
                        }
                    }
                    wr
                }
                Err(Errno::INTR) => false,
                Err(_) => {
                    drop(pfds);
                    drop(guards);
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
            }
        };

        if wake_ready {
            drain_wake_pipe(&wake_read);
        }

        let mut any_ready_dead = false;
        for (idx, rev) in ready_events {
            let Some(a) = active.get_mut(idx) else {
                continue;
            };
            if rev.intersects(PollFlags::ERR | PollFlags::NVAL) {
                if !a.closing {
                    a.close_code = 1006;
                }
                a.dead = true;
                any_ready_dead = true;
                continue;
            }
            if rev.contains(PollFlags::IN) && !a.closing {
                let read_res = {
                    let mut g = a
                        .stream
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.read_nonblocking_drain(&mut a.in_buf, MAX_MESSAGE * 2)
                };
                match read_res {
                    Ok((n, saw_eof)) => {
                        if n > 0 {
                            a.last_rx = Instant::now();
                        }
                        step_inbound_frames(a, &state, &task_sink, saw_eof);
                        if a.dead {
                            any_ready_dead = true;
                        }
                    }
                    Err(_) => {
                        if !a.closing {
                            a.close_code = 1006;
                        }
                        a.dead = true;
                        any_ready_dead = true;
                    }
                }
            } else if rev.contains(PollFlags::HUP) && !a.closing {
                a.close_code = 1006;
                a.dead = true;
                any_ready_dead = true;
            }
        }

        if any_ready_dead {
            cleanup_dead_ws(&mut active, &state, &task_sink);
        }
    }
}

fn cleanup_dead_ws(
    active: &mut Vec<ActiveWs>,
    state: &Arc<Mutex<WsHubState>>,
    task_sink: &WsTaskSink,
) {
    let mut dead_ids: Vec<(u64, u16)> = Vec::new();
    for a in active.iter().filter(|a| a.dead) {
        a.stream
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .shutdown_both();
        dead_ids.push((a.id, a.close_code));
    }
    active.retain(|a| !a.dead);
    let mut close_hooks = Vec::new();
    {
        let mut st = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (id, code) in dead_ids {
            if let Some(hook) = st.disconnect(id, code) {
                close_hooks.push(hook);
            }
        }
    }
    for hook in close_hooks {
        task_sink(hook);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn stopped_hub_cannot_activate_a_reserved_socket() -> Result<(), Box<dyn std::error::Error>> {
        let hub = WsHub::with_limits(
            Duration::from_secs(1),
            Duration::from_secs(2),
            1,
            Arc::new(|_| {}),
        )?;
        let reservation = hub.try_reserve().ok_or("expected a reservation")?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let _client = TcpStream::connect(listener.local_addr()?)?;
        let (stream, _) = listener.accept()?;
        hub.shutdown();

        assert!(
            hub.activate(
                reservation,
                ClientStream::Plain(stream),
                Vec::new(),
                "/say".to_string(),
                Vec::new(),
                false,
                None,
                Vec::new(),
            )
            .is_none()
        );
        assert_eq!(hub.active_client_count(), 0);
        Ok(())
    }

    #[test]
    fn ws_hub_enforces_capacity_and_idle_liveness_timeout() -> Result<(), Box<dyn std::error::Error>>
    {
        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
        let sink: WsTaskSink = Arc::new(move |task| {
            if let WsWorkerTask::Close { ws_id, code, .. } = task {
                let _ = closed_tx.send((ws_id, code));
            }
        });
        let hub = WsHub::with_limits(
            Duration::from_millis(40),
            Duration::from_millis(120),
            1,
            sink,
        )?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;

        let mut c1 = TcpStream::connect(addr)?;
        let (s1, _) = listener.accept()?;
        c1.set_read_timeout(Some(Duration::from_secs(2)))?;

        let r1 = hub.try_reserve().ok_or("first slot should succeed")?;
        assert!(
            hub.try_reserve().is_none(),
            "second reservation must fail at capacity=1"
        );
        let _ws_id = hub.activate(
            r1,
            ClientStream::Plain(s1),
            vec!["room".to_string()],
            "/say".to_string(),
            Vec::new(),
            false,
            Some("/closed".to_string()),
            Vec::new(),
        );
        assert_eq!(hub.active_client_count(), 1);

        // Client ignores pings -> receives PING (0x89, 0) and then Close(1001) after idle_timeout.
        let mut received = Vec::new();
        c1.read_to_end(&mut received)?;
        assert!(
            received.windows(2).any(|w| w == [0x89, 0x00]),
            "{received:?}"
        );
        assert!(
            received.windows(4).any(|w| w == [0x88, 0x02, 0x03, 0xE9]),
            "{received:?}"
        );

        let (ws_id, code) = closed_rx.recv_timeout(Duration::from_secs(2))?;
        assert_eq!(code, 1001);
        assert!(hub.try_reserve().is_none());
        hub.finish_close(ws_id);
        assert_eq!(hub.active_client_count(), 0);
        assert!(hub.try_reserve().is_some());

        hub.shutdown();
        Ok(())
    }
}
