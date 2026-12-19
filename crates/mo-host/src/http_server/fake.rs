use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use mo_def::limits::{
    MO_LIMIT_HTTP_SERVER_BODY_BYTES, MO_LIMIT_HTTP_SERVER_LISTENERS,
    MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES,
};

use super::wire::{format_sse_event, validate_outgoing_headers, validate_status};
use super::{HttpServerErr, ParsedRequest, WsMsg};

const EPHEMERAL_PORT_START: u16 = 10000;

pub enum FakePoll<T> {
    Ready(T),
    Pending,
}

pub(crate) struct FakeByteQueue {
    buf: VecDeque<u8>,
    eof: bool,
    closed: bool,
}

impl FakeByteQueue {
    fn new() -> Self {
        Self {
            buf: VecDeque::new(),
            eof: false,
            closed: false,
        }
    }

    fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            buf: bytes.into(),
            eof: true,
            closed: false,
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<(), HttpServerErr> {
        if self.eof || self.closed {
            return Err(HttpServerErr::ConnectionClosed);
        }
        self.buf.extend(bytes);
        Ok(())
    }

    pub(crate) fn finish(&mut self) {
        self.eof = true;
    }

    pub(crate) fn close_abrupt(&mut self) {
        self.closed = true;
    }

    pub(crate) fn try_read(
        &mut self,
        max_bytes: usize,
    ) -> FakePoll<Result<Option<Vec<u8>>, HttpServerErr>> {
        let limit = max_bytes.clamp(1, MO_LIMIT_HTTP_SERVER_BODY_BYTES as usize);
        if !self.buf.is_empty() {
            let take = self.buf.len().min(limit);
            let out: Vec<u8> = self.buf.drain(..take).collect();
            return FakePoll::Ready(Ok(Some(out)));
        }
        if self.eof {
            return FakePoll::Ready(Ok(None));
        }
        if self.closed {
            return FakePoll::Ready(Err(HttpServerErr::ConnectionClosed));
        }
        FakePoll::Pending
    }
}

pub(crate) struct FakeWsQueue {
    incoming: VecDeque<WsMsg>,
    peer_closed: bool,
}

impl FakeWsQueue {
    fn new() -> Self {
        Self {
            incoming: VecDeque::new(),
            peer_closed: false,
        }
    }
}

pub(crate) struct FakeWsSide {
    mine: Arc<Mutex<FakeWsQueue>>,
    peer: Arc<Mutex<FakeWsQueue>>,
    closed: bool,
}

impl FakeWsSide {
    pub(crate) fn pair() -> (Self, Self) {
        let a_in = Arc::new(Mutex::new(FakeWsQueue::new()));
        let b_in = Arc::new(Mutex::new(FakeWsQueue::new()));
        let side_a = Self {
            mine: Arc::clone(&a_in),
            peer: Arc::clone(&b_in),
            closed: false,
        };
        let side_b = Self {
            mine: b_in,
            peer: a_in,
            closed: false,
        };
        (side_a, side_b)
    }

    pub(crate) fn try_receive(&mut self) -> FakePoll<Result<WsMsg, HttpServerErr>> {
        if self.closed {
            return FakePoll::Ready(Err(HttpServerErr::ConnectionClosed));
        }
        let mut q = self
            .mine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(msg) = q.incoming.pop_front() {
            if matches!(msg, WsMsg::Closed(_, _)) {
                self.closed = true;
            }
            return FakePoll::Ready(Ok(msg));
        }
        if q.peer_closed {
            self.closed = true;
            return FakePoll::Ready(Err(HttpServerErr::ConnectionClosed));
        }
        FakePoll::Pending
    }

    pub(crate) fn send_text(&mut self, text: String) -> Result<(), HttpServerErr> {
        if self.closed {
            return Err(HttpServerErr::ConnectionClosed);
        }
        if text.len() as u64 > MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES {
            return Err(HttpServerErr::BodyTooLarge(
                MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES as i64,
            ));
        }
        let mut p = self
            .peer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if p.peer_closed {
            return Err(HttpServerErr::ConnectionClosed);
        }
        p.incoming.push_back(WsMsg::Text(text));
        Ok(())
    }

    pub(crate) fn send_bytes(&mut self, bytes: Vec<u8>) -> Result<(), HttpServerErr> {
        if self.closed {
            return Err(HttpServerErr::ConnectionClosed);
        }
        if bytes.len() as u64 > MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES {
            return Err(HttpServerErr::BodyTooLarge(
                MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES as i64,
            ));
        }
        let mut p = self
            .peer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if p.peer_closed {
            return Err(HttpServerErr::ConnectionClosed);
        }
        p.incoming.push_back(WsMsg::Bytes(bytes));
        Ok(())
    }

    pub(crate) fn send_ping(&mut self, bytes: &[u8]) -> Result<(), HttpServerErr> {
        if self.closed {
            return Err(HttpServerErr::ConnectionClosed);
        }
        if bytes.len() > 125 {
            return Err(HttpServerErr::ProtocolError(
                "websocket ping payload exceeds 125 bytes".to_string(),
            ));
        }
        let p = self
            .peer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if p.peer_closed {
            return Err(HttpServerErr::ConnectionClosed);
        }
        Ok(())
    }

    pub(crate) fn send_close(&mut self, code: i64, reason: String) -> Result<(), HttpServerErr> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let mut p = self
            .peer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        p.incoming.push_back(WsMsg::Closed(code, reason));
        p.peer_closed = true;
        Ok(())
    }
}

impl Drop for FakeWsSide {
    fn drop(&mut self) {
        let mut p = self
            .peer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        p.peer_closed = true;
    }
}

pub(crate) struct FakeResponseHead {
    pub(crate) status: i64,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Arc<Mutex<FakeByteQueue>>,
}

pub(crate) struct FakeExchangeInner {
    request: ParsedRequest,
    max_body_bytes: usize,
    is_ws_request: bool,
    request_read: bool,
    body_stream: Option<Arc<Mutex<FakeByteQueue>>>,
    responded: bool,
    response_head: Option<Result<FakeResponseHead, HttpServerErr>>,
    ws_client: Option<Result<FakeWsSide, HttpServerErr>>,
    server_dropped: bool,
}

impl FakeExchangeInner {
    fn new(request: ParsedRequest, max_body_bytes: usize, is_ws_request: bool) -> Self {
        Self {
            request,
            max_body_bytes,
            is_ws_request,
            request_read: false,
            body_stream: None,
            responded: false,
            response_head: None,
            ws_client: None,
            server_dropped: false,
        }
    }

    pub(crate) fn read_request(&mut self) -> Result<ParsedRequest, HttpServerErr> {
        if self.request_read {
            return Err(HttpServerErr::ConnectionClosed);
        }
        self.request_read = true;
        if self.body_stream.is_some() {
            return Ok(ParsedRequest {
                method: self.request.method.clone(),
                path: self.request.path.clone(),
                query: self.request.query.clone(),
                headers: self.request.headers.clone(),
                body: Arc::new(Vec::new()),
                peer: self.request.peer.clone(),
            });
        }
        if self.request.body.len() > self.max_body_bytes {
            return Err(HttpServerErr::BodyTooLarge(self.max_body_bytes as i64));
        }
        Ok(self.request.clone())
    }

    pub(crate) fn body_reader(&mut self) -> Result<Arc<Mutex<FakeByteQueue>>, HttpServerErr> {
        if self.responded {
            return Err(HttpServerErr::AlreadyResponded);
        }
        if let Some(q) = &self.body_stream {
            return Ok(Arc::clone(q));
        }
        if self.request.body.len() > self.max_body_bytes {
            return Err(HttpServerErr::BodyTooLarge(self.max_body_bytes as i64));
        }
        let q = Arc::new(Mutex::new(FakeByteQueue::from_bytes(
            self.request.body.as_ref().clone(),
        )));
        self.body_stream = Some(Arc::clone(&q));
        Ok(q)
    }

    pub(crate) fn write_response(
        &mut self,
        status: i64,
        mut headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> Result<(), HttpServerErr> {
        let code = validate_status(status)?;
        validate_outgoing_headers(&headers)?;
        if self.responded {
            return Err(HttpServerErr::AlreadyResponded);
        }
        self.responded = true;
        let is_head = self.request.method == "HEAD";
        let no_body = code == 204 || code == 304 || is_head;
        let mut explicit_cl: Option<usize> = None;
        headers.retain(|(k, v)| {
            if k.eq_ignore_ascii_case("content-length") {
                if let Ok(n) = v.trim().parse::<usize>() {
                    explicit_cl = Some(n);
                }
                return false;
            }
            !k.eq_ignore_ascii_case("transfer-encoding") && !k.eq_ignore_ascii_case("connection")
        });
        if code != 204 && code != 304 {
            let cl_val = if is_head && body.is_empty() {
                explicit_cl.unwrap_or(0)
            } else {
                body.len()
            };
            headers.push(("content-length".to_string(), cl_val.to_string()));
        }
        let payload = if no_body { Vec::new() } else { body };
        let q = Arc::new(Mutex::new(FakeByteQueue::from_bytes(payload)));
        self.response_head = Some(Ok(FakeResponseHead {
            status: i64::from(code),
            headers,
            body: q,
        }));
        if self.is_ws_request {
            self.ws_client = Some(Err(HttpServerErr::ProtocolError(
                "server responded with HTTP instead of upgrading WebSocket".to_string(),
            )));
        }
        Ok(())
    }

    pub(crate) fn start_stream(
        &mut self,
        status: i64,
        headers: Vec<(String, String)>,
    ) -> Result<Arc<Mutex<FakeByteQueue>>, HttpServerErr> {
        let code = validate_status(status)?;
        validate_outgoing_headers(&headers)?;
        if self.responded {
            return Err(HttpServerErr::AlreadyResponded);
        }
        self.responded = true;
        let suppress = code == 204 || code == 304 || self.request.method == "HEAD";
        let mut raw_q = FakeByteQueue::new();
        if suppress {
            raw_q.finish();
        }
        let q = Arc::new(Mutex::new(raw_q));
        self.response_head = Some(Ok(FakeResponseHead {
            status: i64::from(code),
            headers,
            body: Arc::clone(&q),
        }));
        if self.is_ws_request {
            self.ws_client = Some(Err(HttpServerErr::ProtocolError(
                "server started HTTP stream instead of upgrading WebSocket".to_string(),
            )));
        }
        Ok(q)
    }

    pub(crate) fn start_sse(
        &mut self,
        mut headers: Vec<(String, String)>,
    ) -> Result<Arc<Mutex<FakeByteQueue>>, HttpServerErr> {
        validate_outgoing_headers(&headers)?;
        if self.responded {
            return Err(HttpServerErr::AlreadyResponded);
        }
        self.responded = true;
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        {
            headers.push(("content-type".to_string(), "text/event-stream".to_string()));
        }
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("cache-control"))
        {
            headers.push(("cache-control".to_string(), "no-cache".to_string()));
        }
        let q = Arc::new(Mutex::new(FakeByteQueue::new()));
        self.response_head = Some(Ok(FakeResponseHead {
            status: 200,
            headers,
            body: Arc::clone(&q),
        }));
        if self.is_ws_request {
            self.ws_client = Some(Err(HttpServerErr::ProtocolError(
                "server started SSE stream instead of upgrading WebSocket".to_string(),
            )));
        }
        Ok(q)
    }

    pub(crate) fn upgrade_ws(&mut self) -> Result<FakeWsSide, HttpServerErr> {
        if self.responded {
            return Err(HttpServerErr::AlreadyResponded);
        }
        if !self.is_ws_request || !self.request.body.is_empty() {
            return Err(HttpServerErr::ProtocolError(
                "invalid WebSocket upgrade request".to_string(),
            ));
        }
        self.responded = true;
        let (server, client) = FakeWsSide::pair();
        self.ws_client = Some(Ok(client));
        Ok(server)
    }

    pub(crate) fn mark_server_dropped(&mut self) {
        self.server_dropped = true;
    }

    pub(crate) fn try_take_response(
        &mut self,
    ) -> FakePoll<Result<FakeResponseHead, HttpServerErr>> {
        if let Some(res) = self.response_head.take() {
            return FakePoll::Ready(res);
        }
        if self.server_dropped {
            return FakePoll::Ready(Err(HttpServerErr::ConnectionClosed));
        }
        FakePoll::Pending
    }

    pub(crate) fn try_take_ws(&mut self) -> FakePoll<Result<FakeWsSide, HttpServerErr>> {
        if let Some(res) = self.ws_client.take() {
            return FakePoll::Ready(res);
        }
        if self.server_dropped {
            return FakePoll::Ready(Err(HttpServerErr::ConnectionClosed));
        }
        FakePoll::Pending
    }
}

pub(crate) struct FakeSseWriter {
    queue: Arc<Mutex<FakeByteQueue>>,
    closed: bool,
}

impl FakeSseWriter {
    pub(crate) fn new(queue: Arc<Mutex<FakeByteQueue>>) -> Self {
        Self {
            queue,
            closed: false,
        }
    }

    pub(crate) fn write_event(
        &mut self,
        event: Option<&str>,
        id: Option<&str>,
        data: &str,
    ) -> Result<(), HttpServerErr> {
        if self.closed {
            return Err(HttpServerErr::ConnectionClosed);
        }
        let wire = format_sse_event(event, id, data);
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(&wire)
    }

    pub(crate) fn ping(&mut self) -> Result<(), HttpServerErr> {
        if self.closed {
            return Err(HttpServerErr::ConnectionClosed);
        }
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(b": ping\n\n")
    }

    pub(crate) fn close(&mut self) {
        if !self.closed {
            self.closed = true;
            self.queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .finish();
        }
    }
}

impl Drop for FakeSseWriter {
    fn drop(&mut self) {
        self.close();
    }
}

pub(crate) struct FakeBodyWriter {
    queue: Arc<Mutex<FakeByteQueue>>,
    finished: bool,
}

impl FakeBodyWriter {
    pub(crate) fn new(queue: Arc<Mutex<FakeByteQueue>>) -> Self {
        Self {
            queue,
            finished: false,
        }
    }

    pub(crate) fn write_chunk(&mut self, bytes: &[u8]) -> Result<(), HttpServerErr> {
        if self.finished {
            return Err(HttpServerErr::ConnectionClosed);
        }
        if bytes.is_empty() {
            return Ok(());
        }
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(bytes)
    }

    pub(crate) fn finish(&mut self) -> Result<(), HttpServerErr> {
        if self.finished {
            return Err(HttpServerErr::ConnectionClosed);
        }
        self.finished = true;
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .finish();
        Ok(())
    }
}

impl Drop for FakeBodyWriter {
    fn drop(&mut self) {
        if !self.finished {
            self.queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .close_abrupt();
        }
    }
}

pub(crate) struct FakeListenerInner {
    pub(crate) port: u16,
    max_body_bytes: usize,
    closed: bool,
    pending: VecDeque<Arc<Mutex<FakeExchangeInner>>>,
    bus: Arc<Mutex<FakeBusInner>>,
}

impl FakeListenerInner {
    pub(crate) fn close(&mut self) {
        if !self.closed {
            self.closed = true;
            while let Some(ex) = self.pending.pop_front() {
                ex.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .mark_server_dropped();
            }
            let mut bus = self
                .bus
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            bus.listeners.remove(&self.port);
        }
    }

    pub(crate) fn try_accept(
        &mut self,
    ) -> FakePoll<Result<Arc<Mutex<FakeExchangeInner>>, HttpServerErr>> {
        if let Some(ex) = self.pending.pop_front() {
            return FakePoll::Ready(Ok(ex));
        }
        if self.closed {
            return FakePoll::Ready(Err(HttpServerErr::ConnectionClosed));
        }
        FakePoll::Pending
    }
}

pub(crate) struct FakeBusInner {
    next_port: u16,
    listeners: HashMap<u16, Arc<Mutex<FakeListenerInner>>>,
}

impl FakeBusInner {
    pub(crate) fn new() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            next_port: EPHEMERAL_PORT_START,
            listeners: HashMap::new(),
        }))
    }

    pub(crate) fn bind(
        bus: &Arc<Mutex<Self>>,
        host: &str,
        port: u16,
        max_body_bytes: usize,
    ) -> Result<Arc<Mutex<FakeListenerInner>>, HttpServerErr> {
        let mut guard = bus
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.listeners.len() as u64 >= MO_LIMIT_HTTP_SERVER_LISTENERS {
            return Err(HttpServerErr::IoError(
                "too many open HTTP listeners".to_string(),
            ));
        }
        let chosen = if port == 0 {
            let mut candidate = guard.next_port;
            let mut tries = 0u32;
            while guard.listeners.contains_key(&candidate) {
                candidate = if candidate == u16::MAX {
                    EPHEMERAL_PORT_START
                } else {
                    candidate + 1
                };
                tries += 1;
                if tries > 55000 {
                    return Err(HttpServerErr::AddressInUse(host.to_owned(), 0));
                }
            }
            guard.next_port = if candidate == u16::MAX {
                EPHEMERAL_PORT_START
            } else {
                candidate + 1
            };
            candidate
        } else {
            if guard.listeners.contains_key(&port) {
                return Err(HttpServerErr::AddressInUse(
                    host.to_owned(),
                    i64::from(port),
                ));
            }
            port
        };
        let listener = Arc::new(Mutex::new(FakeListenerInner {
            port: chosen,
            max_body_bytes,
            closed: false,
            pending: VecDeque::new(),
            bus: Arc::clone(bus),
        }));
        guard.listeners.insert(chosen, Arc::clone(&listener));
        Ok(listener)
    }

    pub(crate) fn enqueue(
        bus: &Arc<Mutex<Self>>,
        port: u16,
        request: ParsedRequest,
        is_ws: bool,
    ) -> Result<Arc<Mutex<FakeExchangeInner>>, HttpServerErr> {
        let listener = {
            let guard = bus
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.listeners.get(&port).cloned()
        };
        let Some(listener) = listener else {
            return Err(HttpServerErr::ConnectionClosed);
        };
        let mut lg = listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if lg.closed {
            return Err(HttpServerErr::ConnectionClosed);
        }
        let ex = Arc::new(Mutex::new(FakeExchangeInner::new(
            request,
            lg.max_body_bytes,
            is_ws,
        )));
        lg.pending.push_back(Arc::clone(&ex));
        Ok(ex)
    }
}
