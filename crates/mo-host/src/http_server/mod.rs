mod fake;
pub(crate) mod poller;
mod wire;

use std::collections::VecDeque;
use std::net::IpAddr;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mo_bytecode::Capability;
use mo_bytecode::types::TypeTable;
use mo_def::HostOpId;
use mo_def::limits::{
    MO_LIMIT_HTTP_SERVER_BODY_BYTES, MO_LIMIT_HTTP_SERVER_IDLE_TIMEOUT_MS,
    MO_LIMIT_HTTP_SERVER_LISTENERS,
};
use mo_heap::{Heap, HeapObj, Value};

use crate::{HandleCounter, HostError, downcast_cap, try_downcast_cap};

pub use fake::FakePoll;
use fake::{
    FakeBodyWriter, FakeBusInner, FakeByteQueue, FakeExchangeInner, FakeListenerInner,
    FakeResponseHead, FakeSseWriter, FakeWsSide,
};
pub use wire::{HttpListenerPool, fuzz_parse_http_request};
use wire::{
    OwnedHandleGuard, RealExchangeInner, RealListenerInner, RealWsInner, format_sse_event,
    parse_tls_config,
};

const ERR_BIND_DENIED: u32 = 0;
const ERR_ADDRESS_IN_USE: u32 = 1;
const ERR_INVALID_TLS: u32 = 2;
const ERR_TOO_MANY_CONNECTIONS: u32 = 3;
const ERR_BODY_TOO_LARGE: u32 = 4;
const ERR_TIMED_OUT: u32 = 5;
const ERR_PROTOCOL_ERROR: u32 = 6;
const ERR_ALREADY_RESPONDED: u32 = 7;
const ERR_CONNECTION_CLOSED: u32 = 8;
const ERR_IO_ERROR: u32 = 9;

const WS_MSG_TEXT: u32 = 0;
const WS_MSG_BYTES: u32 = 1;
const WS_MSG_CLOSED: u32 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindRule {
    pub host: String,
    pub port: u16,
    pub any_port: bool,
}

#[derive(Clone, Debug)]
pub enum HttpServerErr {
    BindDenied(String, i64),
    AddressInUse(String, i64),
    InvalidTls(String),
    TooManyConnections,
    BodyTooLarge(i64),
    TimedOut,
    ProtocolError(String),
    AlreadyResponded,
    ConnectionClosed,
    IoError(String),
}

#[derive(Clone, Debug)]
pub struct ParsedRequest {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub peer: String,
}

#[derive(Clone, Debug)]
pub enum WsMsg {
    Text(String),
    Bytes(Vec<u8>),
    Closed(i64, String),
}

pub type HttpBindHook = Arc<dyn Fn(&str, u16, bool) + Send + Sync>;

pub(crate) struct HttpServerCap {
    pub(crate) allowed_binds: Option<Vec<BindRule>>,
    pub(crate) listeners: Arc<HandleCounter>,
    pub(crate) connections: Arc<HandleCounter>,
    pub(crate) fake_bus: Option<Arc<Mutex<FakeBusInner>>>,
    pub(crate) on_bind: Option<HttpBindHook>,
    pub(crate) listener_pool: Option<Arc<HttpListenerPool>>,
    pub(crate) drain: Option<Arc<AtomicBool>>,
}

#[derive(Clone)]
pub(crate) struct WorkerHttpServer {
    allowed_binds: Option<Vec<BindRule>>,
    listeners: Arc<HandleCounter>,
    connections: Arc<HandleCounter>,
    fake_bus: Option<Arc<Mutex<FakeBusInner>>>,
    on_bind: Option<HttpBindHook>,
    listener_pool: Option<Arc<HttpListenerPool>>,
    drain: Option<Arc<AtomicBool>>,
}

enum ListenerImpl {
    Real(Arc<RealListenerInner>),
    Fake(Arc<Mutex<FakeListenerInner>>),
}

pub(crate) struct HttpListenerCap {
    inner: ListenerImpl,
}

impl Drop for HttpListenerCap {
    fn drop(&mut self) {
        match &self.inner {
            ListenerImpl::Real(r) => r.close(),
            ListenerImpl::Fake(f) => f
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .close(),
        }
    }
}

enum ExchangeImpl {
    Real(Arc<Mutex<RealExchangeInner>>),
    Fake(Arc<Mutex<FakeExchangeInner>>),
    Replay,
}

pub(crate) struct HttpExchangeCap {
    inner: ExchangeImpl,
}

impl Drop for HttpExchangeCap {
    fn drop(&mut self) {
        if let ExchangeImpl::Fake(f) = &self.inner {
            f.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .mark_server_dropped();
        }
    }
}

enum BodyReaderImpl {
    Real(Arc<Mutex<RealExchangeInner>>),
    Fake(Arc<Mutex<FakeByteQueue>>),
}

pub(crate) struct HttpBodyReaderCap {
    inner: BodyReaderImpl,
}

enum BodyWriterImpl {
    Real(Arc<Mutex<RealExchangeInner>>),
    Fake(Arc<Mutex<FakeBodyWriter>>),
}

pub(crate) struct HttpBodyWriterCap {
    inner: BodyWriterImpl,
}

enum SseStreamImpl {
    Real(Arc<Mutex<RealExchangeInner>>),
    Fake(Arc<Mutex<FakeSseWriter>>),
}

pub(crate) struct HttpSseStreamCap {
    inner: SseStreamImpl,
}

impl Drop for HttpSseStreamCap {
    fn drop(&mut self) {
        match &self.inner {
            SseStreamImpl::Real(r) => r
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .close_stream(),
            SseStreamImpl::Fake(f) => f
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .close(),
        }
    }
}

enum WebSocketImpl {
    Real(Arc<Mutex<RealWsInner>>),
    Fake(Arc<Mutex<FakeWsSide>>),
}

pub(crate) struct HttpWebSocketCap {
    inner: WebSocketImpl,
}

pub struct AcceptedExchange {
    inner: Option<ExchangeImpl>,
}

impl AcceptedExchange {
    #[must_use]
    pub fn replay() -> Self {
        Self {
            inner: Some(ExchangeImpl::Replay),
        }
    }
}

impl Drop for AcceptedExchange {
    fn drop(&mut self) {
        if let Some(ExchangeImpl::Fake(f)) = self.inner.take() {
            f.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .mark_server_dropped();
        }
    }
}

pub struct FakeOpenWaiter {
    exchange: Arc<Mutex<FakeExchangeInner>>,
}

pub struct FakeWsWaiter {
    exchange: Arc<Mutex<FakeExchangeInner>>,
}

pub(crate) enum AsyncHttpWorkInner {
    Accept {
        listener: Arc<RealListenerInner>,
        deadline: Instant,
        cancel: Arc<AtomicBool>,
    },
    ReadRequest {
        exchange: Arc<Mutex<RealExchangeInner>>,
        started_at: Instant,
        cancel: Arc<AtomicBool>,
    },
    BodyReader {
        exchange: Arc<Mutex<RealExchangeInner>>,
        started_at: Instant,
        cancel: Arc<AtomicBool>,
    },
    WriteResponse {
        exchange: Arc<Mutex<RealExchangeInner>>,
        status: i64,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    StartStream {
        exchange: Arc<Mutex<RealExchangeInner>>,
        status: i64,
        headers: Vec<(String, String)>,
    },
    StartSse {
        exchange: Arc<Mutex<RealExchangeInner>>,
        headers: Vec<(String, String)>,
    },
    UpgradeWs {
        exchange: Arc<Mutex<RealExchangeInner>>,
    },
    BodyReaderNext {
        exchange: Arc<Mutex<RealExchangeInner>>,
        max_bytes: usize,
        deadline: Instant,
        cancel: Arc<AtomicBool>,
    },
    BodyWriterWrite {
        exchange: Arc<Mutex<RealExchangeInner>>,
        bytes: Vec<u8>,
    },
    BodyWriterFinish {
        exchange: Arc<Mutex<RealExchangeInner>>,
    },
    SseSend {
        exchange: Arc<Mutex<RealExchangeInner>>,
        bytes: Vec<u8>,
    },
    WsReceive {
        ws: Arc<Mutex<RealWsInner>>,
        deadline: Instant,
        cancel: Arc<AtomicBool>,
    },
    WsSendText {
        ws: Arc<Mutex<RealWsInner>>,
        text: String,
    },
    WsSendBytes {
        ws: Arc<Mutex<RealWsInner>>,
        bytes: Vec<u8>,
    },
    WsPing {
        ws: Arc<Mutex<RealWsInner>>,
        bytes: Vec<u8>,
    },
    WsClose {
        ws: Arc<Mutex<RealWsInner>>,
        code: i64,
        reason: String,
    },
}

pub struct AsyncHttpWork(pub(crate) AsyncHttpWorkInner);

pub(crate) enum AsyncHttpDoneInner {
    Accepted(Result<AcceptedExchange, HttpServerErr>),
    Request(Result<ParsedRequest, HttpServerErr>),
    Unit(Result<(), HttpServerErr>),
    BodyReaderOpened(Result<Arc<Mutex<RealExchangeInner>>, HttpServerErr>),
    StreamStarted(Result<Arc<Mutex<RealExchangeInner>>, HttpServerErr>),
    SseStarted(Result<Arc<Mutex<RealExchangeInner>>, HttpServerErr>),
    WsUpgraded(Result<Arc<Mutex<RealWsInner>>, HttpServerErr>),
    Chunk(Result<Option<Vec<u8>>, HttpServerErr>),
    WsMessage(Result<WsMsg, HttpServerErr>),
}

pub struct AsyncHttpDone(pub(crate) AsyncHttpDoneInner);

impl AsyncHttpWork {
    #[cfg(unix)]
    pub(crate) fn poll_wait_spec(
        &self,
        waker: &Arc<dyn Fn() + Send + Sync>,
    ) -> Option<poller::HttpPollSpec> {
        match &self.0 {
            AsyncHttpWorkInner::Accept {
                listener,
                deadline,
                cancel,
            } => listener.poll_wait_spec(*deadline, cancel, waker),
            AsyncHttpWorkInner::ReadRequest {
                exchange,
                started_at,
                cancel,
            }
            | AsyncHttpWorkInner::BodyReader {
                exchange,
                started_at,
                cancel,
            } => exchange
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .poll_head_spec(*started_at, cancel),
            AsyncHttpWorkInner::BodyReaderNext {
                exchange,
                deadline,
                cancel,
                ..
            } => exchange
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .poll_body_spec(*deadline, cancel),
            AsyncHttpWorkInner::WsReceive {
                ws,
                deadline,
                cancel,
            } => ws
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .poll_receive_spec(*deadline, cancel),
            _ => None,
        }
    }

    pub fn run(self) -> AsyncHttpDone {
        let inner = match self.0 {
            AsyncHttpWorkInner::Accept {
                listener,
                deadline,
                cancel,
            } => AsyncHttpDoneInner::Accepted(listener.accept_one(deadline, &cancel).map(|ex| {
                AcceptedExchange {
                    inner: Some(ExchangeImpl::Real(Arc::new(Mutex::new(ex)))),
                }
            })),
            AsyncHttpWorkInner::ReadRequest {
                exchange,
                started_at,
                cancel,
            } => AsyncHttpDoneInner::Request(
                exchange
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .read_request(started_at, &cancel),
            ),
            AsyncHttpWorkInner::BodyReader {
                exchange,
                started_at,
                cancel,
            } => {
                let res = exchange
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .open_body_reader(started_at, &cancel);
                AsyncHttpDoneInner::BodyReaderOpened(res.map(|()| exchange))
            }
            AsyncHttpWorkInner::WriteResponse {
                exchange,
                status,
                headers,
                body,
            } => AsyncHttpDoneInner::Unit(
                exchange
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .write_response(status, &headers, &body),
            ),
            AsyncHttpWorkInner::StartStream {
                exchange,
                status,
                headers,
            } => {
                let res = exchange
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .start_stream(status, &headers);
                AsyncHttpDoneInner::StreamStarted(res.map(|()| exchange))
            }
            AsyncHttpWorkInner::StartSse { exchange, headers } => {
                let res = exchange
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .start_sse(&headers);
                AsyncHttpDoneInner::SseStarted(res.map(|()| exchange))
            }
            AsyncHttpWorkInner::UpgradeWs { exchange } => AsyncHttpDoneInner::WsUpgraded(
                exchange
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .upgrade_ws()
                    .map(|ws| Arc::new(Mutex::new(ws))),
            ),
            AsyncHttpWorkInner::BodyReaderNext {
                exchange,
                max_bytes,
                deadline,
                cancel,
            } => AsyncHttpDoneInner::Chunk(
                exchange
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .next_body_chunk(max_bytes, deadline, &cancel),
            ),
            AsyncHttpWorkInner::BodyWriterWrite { exchange, bytes } => AsyncHttpDoneInner::Unit(
                exchange
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .write_stream_chunk(&bytes),
            ),
            AsyncHttpWorkInner::BodyWriterFinish { exchange } => AsyncHttpDoneInner::Unit(
                exchange
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .finish_stream(),
            ),
            AsyncHttpWorkInner::SseSend { exchange, bytes } => AsyncHttpDoneInner::Unit(
                exchange
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .write_sse_bytes(&bytes),
            ),
            AsyncHttpWorkInner::WsReceive {
                ws,
                deadline,
                cancel,
            } => AsyncHttpDoneInner::WsMessage(
                ws.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .receive(deadline, &cancel),
            ),
            AsyncHttpWorkInner::WsSendText { ws, text } => AsyncHttpDoneInner::Unit(
                ws.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .send_text(&text),
            ),
            AsyncHttpWorkInner::WsSendBytes { ws, bytes } => AsyncHttpDoneInner::Unit(
                ws.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .send_bytes(&bytes),
            ),
            AsyncHttpWorkInner::WsPing { ws, bytes } => AsyncHttpDoneInner::Unit(
                ws.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .send_ping(&bytes),
            ),
            AsyncHttpWorkInner::WsClose { ws, code, reason } => AsyncHttpDoneInner::Unit(
                ws.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .send_close(code, &reason),
            ),
        };
        AsyncHttpDone(inner)
    }
}

pub(crate) struct RealHttpServerInit<'a> {
    pub(crate) allowed_binds: Option<Vec<BindRule>>,
    pub(crate) listeners: &'a Arc<HandleCounter>,
    pub(crate) connections: &'a Arc<HandleCounter>,
    pub(crate) on_bind: Option<HttpBindHook>,
    pub(crate) listener_pool: Option<Arc<HttpListenerPool>>,
    pub(crate) drain: Option<Arc<AtomicBool>>,
}

pub(crate) fn make_real_http_server(
    heap: &Heap,
    ty: u32,
    init: RealHttpServerInit<'_>,
) -> Result<Value, HostError> {
    Ok(heap.alloc_capability(
        Capability::HttpServer,
        ty,
        Rc::new(HttpServerCap {
            allowed_binds: init.allowed_binds,
            listeners: Arc::clone(init.listeners),
            connections: Arc::clone(init.connections),
            fake_bus: None,
            on_bind: init.on_bind,
            listener_pool: init.listener_pool,
            drain: init.drain,
        }),
    )?)
}

pub fn make_fake_http_server(heap: &Heap, ty: u32) -> Result<Value, HostError> {
    Ok(heap.alloc_capability(
        Capability::HttpServer,
        ty,
        Rc::new(HttpServerCap {
            allowed_binds: None,
            listeners: Arc::new(HandleCounter::new(0)),
            connections: Arc::new(HandleCounter::new(0)),
            fake_bus: Some(FakeBusInner::new()),
            on_bind: None,
            listener_pool: None,
            drain: None,
        }),
    )?)
}

pub(crate) fn fork_worker_http_server(value: &Value) -> Option<WorkerHttpServer> {
    let cap = try_downcast_cap::<HttpServerCap>(value)?;
    if cap.fake_bus.is_some() {
        return None;
    }
    Some(WorkerHttpServer {
        allowed_binds: cap.allowed_binds.clone(),
        listeners: Arc::clone(&cap.listeners),
        connections: Arc::clone(&cap.connections),
        fake_bus: None,
        on_bind: cap.on_bind.clone(),
        listener_pool: cap.listener_pool.clone(),
        drain: cap.drain.clone(),
    })
}

pub(crate) fn fork_fake_http_server(value: &Value) -> Option<WorkerHttpServer> {
    let cap = try_downcast_cap::<HttpServerCap>(value)?;
    cap.fake_bus.as_ref()?;
    Some(WorkerHttpServer {
        allowed_binds: cap.allowed_binds.clone(),
        listeners: Arc::clone(&cap.listeners),
        connections: Arc::clone(&cap.connections),
        fake_bus: cap.fake_bus.clone(),
        on_bind: cap.on_bind.clone(),
        listener_pool: cap.listener_pool.clone(),
        drain: cap.drain.clone(),
    })
}

pub(crate) fn restore_worker_http_server(
    heap: &Heap,
    ty: u32,
    seed: &WorkerHttpServer,
) -> Result<Value, HostError> {
    Ok(heap.alloc_capability(
        Capability::HttpServer,
        ty,
        Rc::new(HttpServerCap {
            allowed_binds: seed.allowed_binds.clone(),
            listeners: Arc::clone(&seed.listeners),
            connections: Arc::clone(&seed.connections),
            fake_bus: seed.fake_bus.clone(),
            on_bind: seed.on_bind.clone(),
            listener_pool: seed.listener_pool.clone(),
            drain: seed.drain.clone(),
        }),
    )?)
}

pub fn is_fake_handle(value: &Value) -> bool {
    if let Some(l) = try_downcast_cap::<HttpListenerCap>(value) {
        return matches!(l.inner, ListenerImpl::Fake(_));
    }
    if let Some(r) = try_downcast_cap::<HttpBodyReaderCap>(value) {
        return matches!(r.inner, BodyReaderImpl::Fake(_));
    }
    if let Some(w) = try_downcast_cap::<HttpWebSocketCap>(value) {
        return matches!(w.inner, WebSocketImpl::Fake(_));
    }
    false
}

pub fn is_fake_listener(value: &Value) -> bool {
    try_downcast_cap::<HttpListenerCap>(value)
        .is_some_and(|l| matches!(l.inner, ListenerImpl::Fake(_)))
}

pub fn is_fake_http_host_op(op: HostOpId, args: &[Value]) -> bool {
    if op == HostOpId::HttpServerFake {
        return true;
    }
    let Some(first) = args.first() else {
        return false;
    };
    match op {
        HostOpId::HttpServerAllowBind
        | HostOpId::HttpServerListen
        | HostOpId::HttpServerFakeOpen
        | HostOpId::HttpServerFakeWs => {
            try_downcast_cap::<HttpServerCap>(first).is_some_and(|c| c.fake_bus.is_some())
        }
        HostOpId::HttpListenerPort
        | HostOpId::HttpListenerAcceptSpawn
        | HostOpId::HttpListenerClose => is_fake_listener(first),
        HostOpId::HttpExchangeRequest
        | HostOpId::HttpExchangeBodyReader
        | HostOpId::HttpExchangeRespond
        | HostOpId::HttpExchangeStartStream
        | HostOpId::HttpExchangeStartSse
        | HostOpId::HttpExchangeUpgradeWs => try_downcast_cap::<HttpExchangeCap>(first)
            .is_some_and(|e| matches!(e.inner, ExchangeImpl::Fake(_))),
        HostOpId::HttpBodyReaderNext => try_downcast_cap::<HttpBodyReaderCap>(first)
            .is_some_and(|r| matches!(r.inner, BodyReaderImpl::Fake(_))),
        HostOpId::HttpBodyWriterWrite | HostOpId::HttpBodyWriterFinish => {
            try_downcast_cap::<HttpBodyWriterCap>(first)
                .is_some_and(|w| matches!(w.inner, BodyWriterImpl::Fake(_)))
        }
        HostOpId::HttpSseSend | HostOpId::HttpSsePing | HostOpId::HttpSseClose => {
            try_downcast_cap::<HttpSseStreamCap>(first)
                .is_some_and(|s| matches!(s.inner, SseStreamImpl::Fake(_)))
        }
        HostOpId::HttpWsReceive
        | HostOpId::HttpWsSendText
        | HostOpId::HttpWsSendBytes
        | HostOpId::HttpWsPing
        | HostOpId::HttpWsClose => try_downcast_cap::<HttpWebSocketCap>(first)
            .is_some_and(|w| matches!(w.inner, WebSocketImpl::Fake(_))),
        _ => false,
    }
}

pub fn prepare_real_accept(
    listener_val: &Value,
    timeout: Duration,
    cancel: Arc<AtomicBool>,
) -> Option<AsyncHttpWork> {
    let cap = try_downcast_cap::<HttpListenerCap>(listener_val)?;
    let ListenerImpl::Real(inner) = &cap.inner else {
        return None;
    };
    Some(AsyncHttpWork(AsyncHttpWorkInner::Accept {
        listener: Arc::clone(inner),
        deadline: Instant::now() + timeout,
        cancel,
    }))
}

pub fn try_fake_accept(listener_val: &Value) -> FakePoll<Result<AcceptedExchange, HttpServerErr>> {
    let cap = downcast_cap::<HttpListenerCap>(listener_val, "HttpServer.Listener capability");
    let ListenerImpl::Fake(inner) = &cap.inner else {
        return FakePoll::Ready(Err(HttpServerErr::ConnectionClosed));
    };
    match inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .try_accept()
    {
        FakePoll::Pending => FakePoll::Pending,
        FakePoll::Ready(Ok(ex)) => FakePoll::Ready(Ok(AcceptedExchange {
            inner: Some(ExchangeImpl::Fake(ex)),
        })),
        FakePoll::Ready(Err(e)) => FakePoll::Ready(Err(e)),
    }
}

pub fn alloc_accepted_exchange(
    heap: &Heap,
    exchange_ty: u32,
    mut accepted: AcceptedExchange,
) -> Result<Value, HostError> {
    let Some(inner) = accepted.inner.take() else {
        return Err(HostError::Internal {
            reason: "accepted HTTP exchange already consumed",
        });
    };
    if matches!(inner, ExchangeImpl::Replay) {
        return Ok(heap.alloc_capability(
            Capability::HttpExchange,
            exchange_ty,
            Rc::new(crate::trace::ReplayHandleCap { id: 0 }),
        )?);
    }
    Ok(heap.alloc_capability(
        Capability::HttpExchange,
        exchange_ty,
        Rc::new(HttpExchangeCap { inner }),
    )?)
}

pub fn start_fake_open(
    args: &[Value],
    is_ws: bool,
) -> Result<Result<FakeOpenWaiter, HttpServerErr>, HostError> {
    let cap = downcast_cap::<HttpServerCap>(&args[0], "HttpServer capability");
    let Some(bus) = &cap.fake_bus else {
        return Ok(Err(HttpServerErr::ProtocolError(
            "open_fake requires HttpServer.fake()".to_string(),
        )));
    };
    let port_i64 = args[1].as_int();
    let Ok(port) = u16::try_from(port_i64) else {
        return Ok(Err(HttpServerErr::ConnectionClosed));
    };
    let method = args[2].as_text().to_owned();
    let path = args[3].as_text().to_owned();
    let query = read_text_pair_list(&args[4]);
    let mut headers = read_text_pair_list(&args[5]);
    for (k, _) in &mut headers {
        *k = k.to_ascii_lowercase();
    }
    let body = args[6].as_bytes().to_vec();
    let req = ParsedRequest {
        method,
        path,
        query,
        headers,
        body,
        peer: "127.0.0.1:0".to_string(),
    };
    match FakeBusInner::enqueue(bus, port, req, is_ws) {
        Ok(ex) => Ok(Ok(FakeOpenWaiter { exchange: ex })),
        Err(e) => Ok(Err(e)),
    }
}

pub fn start_fake_ws(args: &[Value]) -> Result<Result<FakeWsWaiter, HttpServerErr>, HostError> {
    match start_fake_open(args, true)? {
        Ok(w) => Ok(Ok(FakeWsWaiter {
            exchange: w.exchange,
        })),
        Err(e) => Ok(Err(e)),
    }
}

pub fn poll_fake_open(
    waiter: &FakeOpenWaiter,
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
) -> FakePoll<Result<Value, HostError>> {
    let poll = waiter
        .exchange
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .try_take_response();
    match poll {
        FakePoll::Pending => FakePoll::Pending,
        FakePoll::Ready(Ok(head)) => {
            FakePoll::Ready(build_open_fake_ok(heap, types, result_ty, head))
        }
        FakePoll::Ready(Err(err)) => FakePoll::Ready(make_http_err(heap, types, result_ty, &err)),
    }
}

pub fn poll_fake_ws(
    waiter: &FakeWsWaiter,
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
) -> FakePoll<Result<Value, HostError>> {
    let poll = waiter
        .exchange
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .try_take_ws();
    match poll {
        FakePoll::Pending => FakePoll::Pending,
        FakePoll::Ready(Ok(side)) => {
            let ok_ty = types.get(result_ty).cases[0].fields[0].ty;
            let res = heap
                .alloc_capability(
                    Capability::HttpWebSocket,
                    ok_ty,
                    Rc::new(HttpWebSocketCap {
                        inner: WebSocketImpl::Fake(Arc::new(Mutex::new(side))),
                    }),
                )
                .and_then(|v| heap.make_result(types, result_ty, Ok(v)))
                .map_err(HostError::from);
            FakePoll::Ready(res)
        }
        FakePoll::Ready(Err(err)) => FakePoll::Ready(make_http_err(heap, types, result_ty, &err)),
    }
}

pub fn poll_fake_body_reader(
    reader_val: &Value,
    max_bytes: usize,
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
) -> FakePoll<Result<Value, HostError>> {
    let cap = downcast_cap::<HttpBodyReaderCap>(reader_val, "HttpServer.BodyReader capability");
    let BodyReaderImpl::Fake(q) = &cap.inner else {
        return FakePoll::Ready(make_http_err(
            heap,
            types,
            result_ty,
            &HttpServerErr::ConnectionClosed,
        ));
    };
    let poll = q
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .try_read(max_bytes);
    match poll {
        FakePoll::Pending => FakePoll::Pending,
        FakePoll::Ready(Ok(opt)) => {
            FakePoll::Ready(build_chunk_result(heap, types, result_ty, opt))
        }
        FakePoll::Ready(Err(err)) => FakePoll::Ready(make_http_err(heap, types, result_ty, &err)),
    }
}

pub fn poll_fake_ws_receive(
    ws_val: &Value,
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
) -> FakePoll<Result<Value, HostError>> {
    let cap = downcast_cap::<HttpWebSocketCap>(ws_val, "HttpServer.WebSocket capability");
    let WebSocketImpl::Fake(side) = &cap.inner else {
        return FakePoll::Ready(make_http_err(
            heap,
            types,
            result_ty,
            &HttpServerErr::ConnectionClosed,
        ));
    };
    let poll = side
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .try_receive();
    match poll {
        FakePoll::Pending => FakePoll::Pending,
        FakePoll::Ready(Ok(msg)) => {
            FakePoll::Ready(build_ws_msg_result(heap, types, result_ty, msg))
        }
        FakePoll::Ready(Err(err)) => FakePoll::Ready(make_http_err(heap, types, result_ty, &err)),
    }
}

pub fn make_http_err(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    err: &HttpServerErr,
) -> Result<Value, HostError> {
    let err_ty = types.get(result_ty).cases[1].fields[0].ty;
    let err_val = alloc_http_server_error(heap, types, err_ty, err)?;
    Ok(heap.make_result(types, result_ty, Err(err_val))?)
}

fn alloc_http_server_error(
    heap: &Heap,
    types: &TypeTable,
    err_ty: u32,
    err: &HttpServerErr,
) -> Result<Value, HostError> {
    let (tag, fields) = match err {
        HttpServerErr::BindDenied(host, port) => (
            ERR_BIND_DENIED,
            vec![heap.alloc_text(host.clone())?, Value::Int(*port)],
        ),
        HttpServerErr::AddressInUse(host, port) => (
            ERR_ADDRESS_IN_USE,
            vec![heap.alloc_text(host.clone())?, Value::Int(*port)],
        ),
        HttpServerErr::InvalidTls(reason) => {
            (ERR_INVALID_TLS, vec![heap.alloc_text(reason.clone())?])
        }
        HttpServerErr::TooManyConnections => (ERR_TOO_MANY_CONNECTIONS, Vec::new()),
        HttpServerErr::BodyTooLarge(limit) => (ERR_BODY_TOO_LARGE, vec![Value::Int(*limit)]),
        HttpServerErr::TimedOut => (ERR_TIMED_OUT, Vec::new()),
        HttpServerErr::ProtocolError(reason) => {
            (ERR_PROTOCOL_ERROR, vec![heap.alloc_text(reason.clone())?])
        }
        HttpServerErr::AlreadyResponded => (ERR_ALREADY_RESPONDED, Vec::new()),
        HttpServerErr::ConnectionClosed => (ERR_CONNECTION_CLOSED, Vec::new()),
        HttpServerErr::IoError(reason) => (ERR_IO_ERROR, vec![heap.alloc_text(reason.clone())?]),
    };
    Ok(heap.make_case(types, err_ty, tag, fields)?)
}

fn build_ws_msg_result(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    msg: WsMsg,
) -> Result<Value, HostError> {
    let msg_ty = types.get(result_ty).cases[0].fields[0].ty;
    let (tag, fields) = match msg {
        WsMsg::Text(s) => (WS_MSG_TEXT, vec![heap.alloc_text(s)?]),
        WsMsg::Bytes(b) => (WS_MSG_BYTES, vec![heap.alloc_bytes(b)?]),
        WsMsg::Closed(code, reason) => (
            WS_MSG_CLOSED,
            vec![Value::Int(code), heap.alloc_text(reason)?],
        ),
    };
    let val = heap.make_case(types, msg_ty, tag, fields)?;
    Ok(heap.make_result(types, result_ty, Ok(val))?)
}

fn build_chunk_result(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    opt: Option<Vec<u8>>,
) -> Result<Value, HostError> {
    let opt_ty = types.get(result_ty).cases[0].fields[0].ty;
    let opt_val = match opt {
        Some(bytes) => {
            let b = heap.alloc_bytes(bytes)?;
            heap.make_option(types, opt_ty, Some(b))?
        }
        None => heap.make_option(types, opt_ty, None)?,
    };
    Ok(heap.make_result(types, result_ty, Ok(opt_val))?)
}

fn alloc_text_pair_list(
    heap: &Heap,
    types: &TypeTable,
    list_ty: u32,
    pairs: Vec<(String, String)>,
) -> Result<Value, HostError> {
    let pair_ty = types.get(list_ty).parameters[0];
    let Some(pair_layout) = types.find_tuple_layout(pair_ty) else {
        return Err(HostError::Internal {
            reason: "missing tuple layout for (Text, Text)",
        });
    };
    let mut items = VecDeque::with_capacity(pairs.len());
    for (k, v) in pairs {
        let kv = heap.alloc_text(k)?;
        let vv = heap.alloc_text(v)?;
        items.push_back(heap.construct(types, pair_layout, vec![kv, vv])?);
    }
    Ok(heap.alloc_list(items)?)
}

fn tuple_field(val: &Value, idx: usize) -> Value {
    match val.as_heap_ref().obj() {
        HeapObj::Tuple { fields, .. } | HeapObj::Record { fields, .. } => fields[idx].clone(),
        _ => Value::Unit,
    }
}

fn read_text_pair_list(val: &Value) -> Vec<(String, String)> {
    let list = val.as_list();
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let k = tuple_field(item, 0).as_text().to_owned();
        let v = tuple_field(item, 1).as_text().to_owned();
        out.push((k, v));
    }
    out
}

fn build_request_result(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    req: ParsedRequest,
) -> Result<Value, HostError> {
    let tup_ty = types.get(result_ty).cases[0].fields[0].ty;
    let tup_def = types.get(tup_ty);
    let query_list_ty = tup_def.parameters[2];
    let header_list_ty = tup_def.parameters[3];
    let Some(tup_layout) = types.find_tuple_layout(tup_ty) else {
        return Err(HostError::Internal {
            reason: "missing tuple layout for HttpServer.Exchange.read_request",
        });
    };
    let method = heap.alloc_text(req.method)?;
    let path = heap.alloc_text(req.path)?;
    let query = alloc_text_pair_list(heap, types, query_list_ty, req.query)?;
    let headers = alloc_text_pair_list(heap, types, header_list_ty, req.headers)?;
    let body = heap.alloc_bytes(req.body)?;
    let peer = heap.alloc_text(req.peer)?;
    let tup = heap.construct(
        types,
        tup_layout,
        vec![method, path, query, headers, body, peer],
    )?;
    Ok(heap.make_result(types, result_ty, Ok(tup))?)
}

fn build_open_fake_ok(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    head: FakeResponseHead,
) -> Result<Value, HostError> {
    let tup_ty = types.get(result_ty).cases[0].fields[0].ty;
    let tup_def = types.get(tup_ty);
    let headers_ty = tup_def.parameters[1];
    let reader_ty = tup_def.parameters[2];
    let Some(tup_layout) = types.find_tuple_layout(tup_ty) else {
        return Err(HostError::Internal {
            reason: "missing tuple layout for HttpServer.open_fake",
        });
    };
    let headers = alloc_text_pair_list(heap, types, headers_ty, head.headers)?;
    let reader = heap.alloc_capability(
        Capability::HttpBodyReader,
        reader_ty,
        Rc::new(HttpBodyReaderCap {
            inner: BodyReaderImpl::Fake(head.body),
        }),
    )?;
    let tup = heap.construct(
        types,
        tup_layout,
        vec![Value::Int(head.status), headers, reader],
    )?;
    Ok(heap.make_result(types, result_ty, Ok(tup))?)
}

fn parse_ip_host(host: &str) -> Option<IpAddr> {
    let stripped = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    stripped.parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
}

fn hosts_match(rule_host: &str, req_host: &str) -> bool {
    match (parse_ip_host(rule_host), parse_ip_host(req_host)) {
        (Some(a), Some(b)) => a == b,
        (None, None) => rule_host.eq_ignore_ascii_case(req_host),
        _ => false,
    }
}

fn bind_allowed(allowed: &Option<Vec<BindRule>>, host: &str, port: u16) -> bool {
    let Some(rules) = allowed else {
        return true;
    };
    rules
        .iter()
        .any(|r| hosts_match(&r.host, host) && (r.any_port || r.port == port))
}

fn narrow_bind_rules(existing: &Option<Vec<BindRule>>, host: String, port: u16) -> Vec<BindRule> {
    let candidate = BindRule {
        host: host.clone(),
        port,
        any_port: false,
    };
    match existing {
        None => vec![candidate],
        Some(_) => {
            if bind_allowed(existing, &host, port) {
                vec![candidate]
            } else {
                Vec::new()
            }
        }
    }
}

pub(crate) fn prepare_blocking_http_io(
    op: HostOpId,
    args: &[Value],
    cancel: Arc<AtomicBool>,
) -> Result<Option<AsyncHttpWork>, HostError> {
    let inner = match op {
        HostOpId::HttpExchangeRequest => {
            let Some(cap) = try_downcast_cap::<HttpExchangeCap>(&args[0]) else {
                return Ok(None);
            };
            let ExchangeImpl::Real(ex) = &cap.inner else {
                return Ok(None);
            };
            AsyncHttpWorkInner::ReadRequest {
                exchange: Arc::clone(ex),
                started_at: Instant::now(),
                cancel,
            }
        }
        HostOpId::HttpExchangeBodyReader => {
            let Some(cap) = try_downcast_cap::<HttpExchangeCap>(&args[0]) else {
                return Ok(None);
            };
            let ExchangeImpl::Real(ex) = &cap.inner else {
                return Ok(None);
            };
            AsyncHttpWorkInner::BodyReader {
                exchange: Arc::clone(ex),
                started_at: Instant::now(),
                cancel,
            }
        }
        HostOpId::HttpExchangeRespond => {
            let Some(cap) = try_downcast_cap::<HttpExchangeCap>(&args[0]) else {
                return Ok(None);
            };
            let ExchangeImpl::Real(ex) = &cap.inner else {
                return Ok(None);
            };
            AsyncHttpWorkInner::WriteResponse {
                exchange: Arc::clone(ex),
                status: args[1].as_int(),
                headers: read_text_pair_list(&args[2]),
                body: args[3].as_bytes().to_vec(),
            }
        }
        HostOpId::HttpExchangeStartStream => {
            let Some(cap) = try_downcast_cap::<HttpExchangeCap>(&args[0]) else {
                return Ok(None);
            };
            let ExchangeImpl::Real(ex) = &cap.inner else {
                return Ok(None);
            };
            AsyncHttpWorkInner::StartStream {
                exchange: Arc::clone(ex),
                status: args[1].as_int(),
                headers: read_text_pair_list(&args[2]),
            }
        }
        HostOpId::HttpExchangeStartSse => {
            let Some(cap) = try_downcast_cap::<HttpExchangeCap>(&args[0]) else {
                return Ok(None);
            };
            let ExchangeImpl::Real(ex) = &cap.inner else {
                return Ok(None);
            };
            AsyncHttpWorkInner::StartSse {
                exchange: Arc::clone(ex),
                headers: read_text_pair_list(&args[1]),
            }
        }
        HostOpId::HttpExchangeUpgradeWs => {
            let Some(cap) = try_downcast_cap::<HttpExchangeCap>(&args[0]) else {
                return Ok(None);
            };
            let ExchangeImpl::Real(ex) = &cap.inner else {
                return Ok(None);
            };
            AsyncHttpWorkInner::UpgradeWs {
                exchange: Arc::clone(ex),
            }
        }
        HostOpId::HttpBodyReaderNext => {
            let timeout_us = args[2].as_duration();
            if timeout_us < 0 {
                return Err(HostError::Bug {
                    reason: "negative timeout duration",
                    detail: None,
                });
            }
            let Some(cap) = try_downcast_cap::<HttpBodyReaderCap>(&args[0]) else {
                return Ok(None);
            };
            let BodyReaderImpl::Real(ex) = &cap.inner else {
                return Ok(None);
            };
            let max_bytes = usize::try_from(args[1].as_int().max(1)).unwrap_or(65536);
            AsyncHttpWorkInner::BodyReaderNext {
                exchange: Arc::clone(ex),
                max_bytes,
                deadline: Instant::now() + Duration::from_micros(timeout_us as u64),
                cancel,
            }
        }
        HostOpId::HttpBodyWriterWrite => {
            let Some(cap) = try_downcast_cap::<HttpBodyWriterCap>(&args[0]) else {
                return Ok(None);
            };
            let BodyWriterImpl::Real(ex) = &cap.inner else {
                return Ok(None);
            };
            AsyncHttpWorkInner::BodyWriterWrite {
                exchange: Arc::clone(ex),
                bytes: args[1].as_bytes().to_vec(),
            }
        }
        HostOpId::HttpBodyWriterFinish => {
            let Some(cap) = try_downcast_cap::<HttpBodyWriterCap>(&args[0]) else {
                return Ok(None);
            };
            let BodyWriterImpl::Real(ex) = &cap.inner else {
                return Ok(None);
            };
            AsyncHttpWorkInner::BodyWriterFinish {
                exchange: Arc::clone(ex),
            }
        }
        HostOpId::HttpSseSend => {
            let Some(cap) = try_downcast_cap::<HttpSseStreamCap>(&args[0]) else {
                return Ok(None);
            };
            let SseStreamImpl::Real(ex) = &cap.inner else {
                return Ok(None);
            };
            let ev = opt_text(&args[1]);
            let id = opt_text(&args[2]);
            let data = args[3].as_text();
            AsyncHttpWorkInner::SseSend {
                exchange: Arc::clone(ex),
                bytes: format_sse_event(ev.as_deref(), id.as_deref(), data),
            }
        }
        HostOpId::HttpSsePing => {
            let Some(cap) = try_downcast_cap::<HttpSseStreamCap>(&args[0]) else {
                return Ok(None);
            };
            let SseStreamImpl::Real(ex) = &cap.inner else {
                return Ok(None);
            };
            AsyncHttpWorkInner::SseSend {
                exchange: Arc::clone(ex),
                bytes: b": ping\n\n".to_vec(),
            }
        }
        HostOpId::HttpWsReceive => {
            let timeout_us = args[1].as_duration();
            if timeout_us < 0 {
                return Err(HostError::Bug {
                    reason: "negative timeout duration",
                    detail: None,
                });
            }
            let Some(cap) = try_downcast_cap::<HttpWebSocketCap>(&args[0]) else {
                return Ok(None);
            };
            let WebSocketImpl::Real(ws) = &cap.inner else {
                return Ok(None);
            };
            AsyncHttpWorkInner::WsReceive {
                ws: Arc::clone(ws),
                deadline: Instant::now() + Duration::from_micros(timeout_us as u64),
                cancel,
            }
        }
        HostOpId::HttpWsSendText => {
            let Some(cap) = try_downcast_cap::<HttpWebSocketCap>(&args[0]) else {
                return Ok(None);
            };
            let WebSocketImpl::Real(ws) = &cap.inner else {
                return Ok(None);
            };
            AsyncHttpWorkInner::WsSendText {
                ws: Arc::clone(ws),
                text: args[1].as_text().to_owned(),
            }
        }
        HostOpId::HttpWsSendBytes => {
            let Some(cap) = try_downcast_cap::<HttpWebSocketCap>(&args[0]) else {
                return Ok(None);
            };
            let WebSocketImpl::Real(ws) = &cap.inner else {
                return Ok(None);
            };
            AsyncHttpWorkInner::WsSendBytes {
                ws: Arc::clone(ws),
                bytes: args[1].as_bytes().to_vec(),
            }
        }
        HostOpId::HttpWsPing => {
            let Some(cap) = try_downcast_cap::<HttpWebSocketCap>(&args[0]) else {
                return Ok(None);
            };
            let WebSocketImpl::Real(ws) = &cap.inner else {
                return Ok(None);
            };
            AsyncHttpWorkInner::WsPing {
                ws: Arc::clone(ws),
                bytes: args[1].as_bytes().to_vec(),
            }
        }
        HostOpId::HttpWsClose => {
            let Some(cap) = try_downcast_cap::<HttpWebSocketCap>(&args[0]) else {
                return Ok(None);
            };
            let WebSocketImpl::Real(ws) = &cap.inner else {
                return Ok(None);
            };
            AsyncHttpWorkInner::WsClose {
                ws: Arc::clone(ws),
                code: args[1].as_int(),
                reason: args[2].as_text().to_owned(),
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(AsyncHttpWork(inner)))
}

pub(crate) fn finish_blocking_http_io(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    done: AsyncHttpDone,
) -> Result<Value, HostError> {
    match done.0 {
        AsyncHttpDoneInner::Accepted(_) => Err(HostError::Internal {
            reason: "accept result must be handled by process scheduler",
        }),
        AsyncHttpDoneInner::Request(res) => match res {
            Ok(req) => build_request_result(heap, types, result_ty, req),
            Err(err) => make_http_err(heap, types, result_ty, &err),
        },
        AsyncHttpDoneInner::Unit(res) => match res {
            Ok(()) => Ok(heap.make_result(types, result_ty, Ok(Value::Unit))?),
            Err(err) => make_http_err(heap, types, result_ty, &err),
        },
        AsyncHttpDoneInner::BodyReaderOpened(res) => match res {
            Ok(ex) => {
                let ok_ty = types.get(result_ty).cases[0].fields[0].ty;
                let cap = heap.alloc_capability(
                    Capability::HttpBodyReader,
                    ok_ty,
                    Rc::new(HttpBodyReaderCap {
                        inner: BodyReaderImpl::Real(ex),
                    }),
                )?;
                Ok(heap.make_result(types, result_ty, Ok(cap))?)
            }
            Err(err) => make_http_err(heap, types, result_ty, &err),
        },
        AsyncHttpDoneInner::StreamStarted(res) => match res {
            Ok(ex) => {
                let ok_ty = types.get(result_ty).cases[0].fields[0].ty;
                let cap = heap.alloc_capability(
                    Capability::HttpBodyWriter,
                    ok_ty,
                    Rc::new(HttpBodyWriterCap {
                        inner: BodyWriterImpl::Real(ex),
                    }),
                )?;
                Ok(heap.make_result(types, result_ty, Ok(cap))?)
            }
            Err(err) => make_http_err(heap, types, result_ty, &err),
        },
        AsyncHttpDoneInner::SseStarted(res) => match res {
            Ok(ex) => {
                let ok_ty = types.get(result_ty).cases[0].fields[0].ty;
                let cap = heap.alloc_capability(
                    Capability::HttpSseStream,
                    ok_ty,
                    Rc::new(HttpSseStreamCap {
                        inner: SseStreamImpl::Real(ex),
                    }),
                )?;
                Ok(heap.make_result(types, result_ty, Ok(cap))?)
            }
            Err(err) => make_http_err(heap, types, result_ty, &err),
        },
        AsyncHttpDoneInner::WsUpgraded(res) => match res {
            Ok(ws) => {
                let ok_ty = types.get(result_ty).cases[0].fields[0].ty;
                let cap = heap.alloc_capability(
                    Capability::HttpWebSocket,
                    ok_ty,
                    Rc::new(HttpWebSocketCap {
                        inner: WebSocketImpl::Real(ws),
                    }),
                )?;
                Ok(heap.make_result(types, result_ty, Ok(cap))?)
            }
            Err(err) => make_http_err(heap, types, result_ty, &err),
        },
        AsyncHttpDoneInner::Chunk(res) => match res {
            Ok(opt) => build_chunk_result(heap, types, result_ty, opt),
            Err(err) => make_http_err(heap, types, result_ty, &err),
        },
        AsyncHttpDoneInner::WsMessage(res) => match res {
            Ok(msg) => build_ws_msg_result(heap, types, result_ty, msg),
            Err(err) => make_http_err(heap, types, result_ty, &err),
        },
    }
}

fn opt_ref(val: &Value) -> Option<Value> {
    match val {
        Value::ChoiceRef { tag: 1, payload } => Some(Value::Ref(payload.clone())),
        _ => None,
    }
}

fn opt_text(val: &Value) -> Option<String> {
    opt_ref(val).map(|v| v.as_text().to_owned())
}

pub(crate) fn call_http_server_op(
    heap: &Heap,
    types: &TypeTable,
    op: HostOpId,
    result_ty: u32,
    args: &[Value],
    cancel: &Arc<AtomicBool>,
) -> Result<Value, HostError> {
    if let Some(work) = prepare_blocking_http_io(op, args, Arc::clone(cancel))? {
        let done = work.run();
        return finish_blocking_http_io(heap, types, result_ty, done);
    }
    match op {
        HostOpId::HttpServerFake => make_fake_http_server(heap, result_ty),
        HostOpId::HttpServerAllowBind => {
            let cap = downcast_cap::<HttpServerCap>(&args[0], "HttpServer capability");
            let host = args[1].as_text().to_owned();
            let port_i64 = args[2].as_int();
            let rules = if let Ok(port) = u16::try_from(port_i64) {
                narrow_bind_rules(&cap.allowed_binds, host, port)
            } else {
                Vec::new()
            };
            Ok(heap.alloc_capability(
                Capability::HttpServer,
                result_ty,
                Rc::new(HttpServerCap {
                    allowed_binds: Some(rules),
                    listeners: Arc::clone(&cap.listeners),
                    connections: Arc::clone(&cap.connections),
                    fake_bus: cap.fake_bus.clone(),
                    on_bind: cap.on_bind.clone(),
                    listener_pool: cap.listener_pool.clone(),
                    drain: cap.drain.clone(),
                }),
            )?)
        }
        HostOpId::HttpServerListen => op_listen(heap, types, result_ty, args),
        HostOpId::HttpListenerPort => {
            let cap = downcast_cap::<HttpListenerCap>(&args[0], "HttpServer.Listener capability");
            let port = match &cap.inner {
                ListenerImpl::Real(r) => r.port(),
                ListenerImpl::Fake(f) => {
                    f.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .port
                }
            };
            Ok(Value::Int(i64::from(port)))
        }
        HostOpId::HttpListenerClose => {
            let cap = downcast_cap::<HttpListenerCap>(&args[0], "HttpServer.Listener capability");
            match &cap.inner {
                ListenerImpl::Real(r) => r.close(),
                ListenerImpl::Fake(f) => f
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .close(),
            }
            Ok(Value::Unit)
        }
        HostOpId::HttpExchangeRequest => {
            let cap = downcast_cap::<HttpExchangeCap>(&args[0], "HttpServer.Exchange capability");
            let ExchangeImpl::Fake(ex) = &cap.inner else {
                return make_http_err(heap, types, result_ty, &HttpServerErr::ConnectionClosed);
            };
            match ex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .read_request()
            {
                Ok(req) => build_request_result(heap, types, result_ty, req),
                Err(err) => make_http_err(heap, types, result_ty, &err),
            }
        }
        HostOpId::HttpExchangeBodyReader => {
            let cap = downcast_cap::<HttpExchangeCap>(&args[0], "HttpServer.Exchange capability");
            let ExchangeImpl::Fake(ex) = &cap.inner else {
                return make_http_err(heap, types, result_ty, &HttpServerErr::ConnectionClosed);
            };
            match ex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .body_reader()
            {
                Ok(q) => {
                    let ok_ty = types.get(result_ty).cases[0].fields[0].ty;
                    let reader = heap.alloc_capability(
                        Capability::HttpBodyReader,
                        ok_ty,
                        Rc::new(HttpBodyReaderCap {
                            inner: BodyReaderImpl::Fake(q),
                        }),
                    )?;
                    Ok(heap.make_result(types, result_ty, Ok(reader))?)
                }
                Err(err) => make_http_err(heap, types, result_ty, &err),
            }
        }
        HostOpId::HttpExchangeRespond => {
            let cap = downcast_cap::<HttpExchangeCap>(&args[0], "HttpServer.Exchange capability");
            let ExchangeImpl::Fake(ex) = &cap.inner else {
                return make_http_err(heap, types, result_ty, &HttpServerErr::ConnectionClosed);
            };
            let res = ex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .write_response(
                    args[1].as_int(),
                    read_text_pair_list(&args[2]),
                    args[3].as_bytes().to_vec(),
                );
            match res {
                Ok(()) => Ok(heap.make_result(types, result_ty, Ok(Value::Unit))?),
                Err(err) => make_http_err(heap, types, result_ty, &err),
            }
        }
        HostOpId::HttpExchangeStartStream => {
            let cap = downcast_cap::<HttpExchangeCap>(&args[0], "HttpServer.Exchange capability");
            let ExchangeImpl::Fake(ex) = &cap.inner else {
                return make_http_err(heap, types, result_ty, &HttpServerErr::ConnectionClosed);
            };
            let res = ex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .start_stream(args[1].as_int(), read_text_pair_list(&args[2]));
            match res {
                Ok(q) => {
                    let ok_ty = types.get(result_ty).cases[0].fields[0].ty;
                    let w = heap.alloc_capability(
                        Capability::HttpBodyWriter,
                        ok_ty,
                        Rc::new(HttpBodyWriterCap {
                            inner: BodyWriterImpl::Fake(Arc::new(Mutex::new(FakeBodyWriter::new(
                                q,
                            )))),
                        }),
                    )?;
                    Ok(heap.make_result(types, result_ty, Ok(w))?)
                }
                Err(err) => make_http_err(heap, types, result_ty, &err),
            }
        }
        HostOpId::HttpExchangeStartSse => {
            let cap = downcast_cap::<HttpExchangeCap>(&args[0], "HttpServer.Exchange capability");
            let ExchangeImpl::Fake(ex) = &cap.inner else {
                return make_http_err(heap, types, result_ty, &HttpServerErr::ConnectionClosed);
            };
            let res = ex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .start_sse(read_text_pair_list(&args[1]));
            match res {
                Ok(q) => {
                    let ok_ty = types.get(result_ty).cases[0].fields[0].ty;
                    let s = heap.alloc_capability(
                        Capability::HttpSseStream,
                        ok_ty,
                        Rc::new(HttpSseStreamCap {
                            inner: SseStreamImpl::Fake(Arc::new(Mutex::new(FakeSseWriter::new(q)))),
                        }),
                    )?;
                    Ok(heap.make_result(types, result_ty, Ok(s))?)
                }
                Err(err) => make_http_err(heap, types, result_ty, &err),
            }
        }
        HostOpId::HttpExchangeUpgradeWs => {
            let cap = downcast_cap::<HttpExchangeCap>(&args[0], "HttpServer.Exchange capability");
            let ExchangeImpl::Fake(ex) = &cap.inner else {
                return make_http_err(heap, types, result_ty, &HttpServerErr::ConnectionClosed);
            };
            let res = ex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .upgrade_ws();
            match res {
                Ok(side) => {
                    let ok_ty = types.get(result_ty).cases[0].fields[0].ty;
                    let ws = heap.alloc_capability(
                        Capability::HttpWebSocket,
                        ok_ty,
                        Rc::new(HttpWebSocketCap {
                            inner: WebSocketImpl::Fake(Arc::new(Mutex::new(side))),
                        }),
                    )?;
                    Ok(heap.make_result(types, result_ty, Ok(ws))?)
                }
                Err(err) => make_http_err(heap, types, result_ty, &err),
            }
        }
        HostOpId::HttpBodyWriterWrite => {
            let cap =
                downcast_cap::<HttpBodyWriterCap>(&args[0], "HttpServer.BodyWriter capability");
            let BodyWriterImpl::Fake(w) = &cap.inner else {
                return make_http_err(heap, types, result_ty, &HttpServerErr::ConnectionClosed);
            };
            match w
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .write_chunk(args[1].as_bytes())
            {
                Ok(()) => Ok(heap.make_result(types, result_ty, Ok(Value::Unit))?),
                Err(err) => make_http_err(heap, types, result_ty, &err),
            }
        }
        HostOpId::HttpBodyWriterFinish => {
            let cap =
                downcast_cap::<HttpBodyWriterCap>(&args[0], "HttpServer.BodyWriter capability");
            let BodyWriterImpl::Fake(w) = &cap.inner else {
                return make_http_err(heap, types, result_ty, &HttpServerErr::ConnectionClosed);
            };
            match w
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .finish()
            {
                Ok(()) => Ok(heap.make_result(types, result_ty, Ok(Value::Unit))?),
                Err(err) => make_http_err(heap, types, result_ty, &err),
            }
        }
        HostOpId::HttpSseSend => {
            let cap = downcast_cap::<HttpSseStreamCap>(&args[0], "HttpServer.SseStream capability");
            let SseStreamImpl::Fake(s) = &cap.inner else {
                return make_http_err(heap, types, result_ty, &HttpServerErr::ConnectionClosed);
            };
            let ev = opt_text(&args[1]);
            let id = opt_text(&args[2]);
            let data = args[3].as_text();
            match s
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .write_event(ev.as_deref(), id.as_deref(), data)
            {
                Ok(()) => Ok(heap.make_result(types, result_ty, Ok(Value::Unit))?),
                Err(err) => make_http_err(heap, types, result_ty, &err),
            }
        }
        HostOpId::HttpSsePing => {
            let cap = downcast_cap::<HttpSseStreamCap>(&args[0], "HttpServer.SseStream capability");
            let SseStreamImpl::Fake(s) = &cap.inner else {
                return make_http_err(heap, types, result_ty, &HttpServerErr::ConnectionClosed);
            };
            match s
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ping()
            {
                Ok(()) => Ok(heap.make_result(types, result_ty, Ok(Value::Unit))?),
                Err(err) => make_http_err(heap, types, result_ty, &err),
            }
        }
        HostOpId::HttpSseClose => {
            let cap = downcast_cap::<HttpSseStreamCap>(&args[0], "HttpServer.SseStream capability");
            match &cap.inner {
                SseStreamImpl::Real(r) => r
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .close_stream(),
                SseStreamImpl::Fake(f) => f
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .close(),
            }
            Ok(Value::Unit)
        }
        HostOpId::HttpWsSendText => {
            let cap = downcast_cap::<HttpWebSocketCap>(&args[0], "HttpServer.WebSocket capability");
            let WebSocketImpl::Fake(ws) = &cap.inner else {
                return make_http_err(heap, types, result_ty, &HttpServerErr::ConnectionClosed);
            };
            match ws
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send_text(args[1].as_text().to_owned())
            {
                Ok(()) => Ok(heap.make_result(types, result_ty, Ok(Value::Unit))?),
                Err(err) => make_http_err(heap, types, result_ty, &err),
            }
        }
        HostOpId::HttpWsSendBytes => {
            let cap = downcast_cap::<HttpWebSocketCap>(&args[0], "HttpServer.WebSocket capability");
            let WebSocketImpl::Fake(ws) = &cap.inner else {
                return make_http_err(heap, types, result_ty, &HttpServerErr::ConnectionClosed);
            };
            match ws
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send_bytes(args[1].as_bytes().to_vec())
            {
                Ok(()) => Ok(heap.make_result(types, result_ty, Ok(Value::Unit))?),
                Err(err) => make_http_err(heap, types, result_ty, &err),
            }
        }
        HostOpId::HttpWsPing => {
            let cap = downcast_cap::<HttpWebSocketCap>(&args[0], "HttpServer.WebSocket capability");
            let WebSocketImpl::Fake(ws) = &cap.inner else {
                return make_http_err(heap, types, result_ty, &HttpServerErr::ConnectionClosed);
            };
            match ws
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send_ping(args[1].as_bytes())
            {
                Ok(()) => Ok(heap.make_result(types, result_ty, Ok(Value::Unit))?),
                Err(err) => make_http_err(heap, types, result_ty, &err),
            }
        }
        HostOpId::HttpWsClose => {
            let cap = downcast_cap::<HttpWebSocketCap>(&args[0], "HttpServer.WebSocket capability");
            let WebSocketImpl::Fake(ws) = &cap.inner else {
                return make_http_err(heap, types, result_ty, &HttpServerErr::ConnectionClosed);
            };
            match ws
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send_close(args[1].as_int(), args[2].as_text().to_owned())
            {
                Ok(()) => Ok(heap.make_result(types, result_ty, Ok(Value::Unit))?),
                Err(err) => make_http_err(heap, types, result_ty, &err),
            }
        }
        HostOpId::HttpBodyReaderNext => {
            let timeout_us = args[2].as_duration();
            if timeout_us < 0 {
                return Err(HostError::Bug {
                    reason: "negative timeout duration",
                    detail: None,
                });
            }
            let max_bytes = usize::try_from(args[1].as_int().max(1)).unwrap_or(65536);
            match poll_fake_body_reader(&args[0], max_bytes, heap, types, result_ty) {
                FakePoll::Ready(res) => res,
                FakePoll::Pending => {
                    make_http_err(heap, types, result_ty, &HttpServerErr::TimedOut)
                }
            }
        }
        HostOpId::HttpWsReceive => {
            let timeout_us = args[1].as_duration();
            if timeout_us < 0 {
                return Err(HostError::Bug {
                    reason: "negative timeout duration",
                    detail: None,
                });
            }
            match poll_fake_ws_receive(&args[0], heap, types, result_ty) {
                FakePoll::Ready(res) => res,
                FakePoll::Pending => {
                    make_http_err(heap, types, result_ty, &HttpServerErr::TimedOut)
                }
            }
        }
        HostOpId::HttpServerFakeOpen | HostOpId::HttpServerFakeWs => {
            make_http_err(heap, types, result_ty, &HttpServerErr::TimedOut)
        }
        HostOpId::HttpListenerAcceptSpawn => Err(HostError::Bug {
            reason: "HttpServer.Listener.accept_spawn requires a running process scheduler",
            detail: None,
        }),
        _ => Err(HostError::Internal {
            reason: "unexpected host operation in http_server",
        }),
    }
}

fn op_listen(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, HostError> {
    let cap = downcast_cap::<HttpServerCap>(&args[0], "HttpServer capability");
    let host = args[1].as_text().to_owned();
    let port_i64 = args[2].as_int();
    let Ok(port) = u16::try_from(port_i64) else {
        return make_http_err(
            heap,
            types,
            result_ty,
            &HttpServerErr::BindDenied(host, port_i64),
        );
    };
    if !bind_allowed(&cap.allowed_binds, &host, port) {
        return make_http_err(
            heap,
            types,
            result_ty,
            &HttpServerErr::BindDenied(host, port_i64),
        );
    }

    let tls_cfg = if let Some(pair) = opt_ref(&args[3]) {
        let cert_val = tuple_field(&pair, 0);
        let key_val = tuple_field(&pair, 1);
        match parse_tls_config(cert_val.as_bytes(), key_val.as_bytes()) {
            Ok(cfg) => Some(cfg),
            Err(err) => return make_http_err(heap, types, result_ty, &err),
        }
    } else {
        None
    };

    let max_body_i64 = args[4].as_int();
    if max_body_i64 < 1 || max_body_i64 as u64 > MO_LIMIT_HTTP_SERVER_BODY_BYTES {
        return make_http_err(
            heap,
            types,
            result_ty,
            &HttpServerErr::ProtocolError("invalid max_body_bytes".to_string()),
        );
    }
    let max_body_bytes = max_body_i64 as usize;

    let idle_us = args[5].as_duration();
    if idle_us <= 0 {
        return make_http_err(
            heap,
            types,
            result_ty,
            &HttpServerErr::ProtocolError("idle_timeout must be positive".to_string()),
        );
    }
    let idle_timeout_ms =
        ((idle_us as u64) / 1000).clamp(1, MO_LIMIT_HTTP_SERVER_IDLE_TIMEOUT_MS * 10);

    let ok_ty = types.get(result_ty).cases[0].fields[0].ty;
    if let Some(bus) = &cap.fake_bus {
        let listener = match FakeBusInner::bind(bus, &host, port, max_body_bytes) {
            Ok(l) => l,
            Err(err) => return make_http_err(heap, types, result_ty, &err),
        };
        let val = heap.alloc_capability(
            Capability::HttpListener,
            ok_ty,
            Rc::new(HttpListenerCap {
                inner: ListenerImpl::Fake(listener),
            }),
        )?;
        return Ok(heap.make_result(types, result_ty, Ok(val))?);
    }

    let Some(listener_guard) =
        OwnedHandleGuard::try_acquire(&cap.listeners, MO_LIMIT_HTTP_SERVER_LISTENERS)
    else {
        return make_http_err(
            heap,
            types,
            result_ty,
            &HttpServerErr::IoError("too many open HTTP listeners".to_string()),
        );
    };

    let is_tls = tls_cfg.is_some();
    let listener = match RealListenerInner::bind(
        &host,
        port,
        tls_cfg,
        max_body_bytes,
        idle_timeout_ms,
        listener_guard,
        Arc::clone(&cap.connections),
        cap.listener_pool.as_ref(),
        cap.drain.clone(),
    ) {
        Ok(l) => Arc::new(l),
        Err(err) => return make_http_err(heap, types, result_ty, &err),
    };
    if let Some(hook) = &cap.on_bind {
        hook(&host, listener.port(), is_tls);
    }
    let val = heap.alloc_capability(
        Capability::HttpListener,
        ok_ty,
        Rc::new(HttpListenerCap {
            inner: ListenerImpl::Real(listener),
        }),
    )?;
    Ok(heap.make_result(types, result_ty, Ok(val))?)
}
