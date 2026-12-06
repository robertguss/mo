use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use mo_def::limits::{
    MO_LIMIT_HTTP_SERVER_BODY_BYTES, MO_LIMIT_HTTP_SERVER_CONNECTIONS,
    MO_LIMIT_HTTP_SERVER_HEADER_BYTES, MO_LIMIT_HTTP_SERVER_HEADER_TIMEOUT_MS,
    MO_LIMIT_HTTP_SERVER_HEADERS, MO_LIMIT_HTTP_SERVER_KEEPALIVE_REQUESTS,
    MO_LIMIT_HTTP_SERVER_TLS_HANDSHAKE_MS, MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES,
};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

use crate::HandleCounter;
use crate::websocket::{self, BINARY, PING, PONG, Step, TEXT, WebSocketFramer};

use super::{HttpServerErr, ParsedRequest, WsMsg};

const TLS_RECORD_BUF_LIMIT: usize = 64 << 10;
const POLL_SLICE_MS: u64 = 10;
const MAX_CHUNK_LINE_BYTES: usize = 4096;

pub(crate) struct OwnedHandleGuard {
    counter: Arc<HandleCounter>,
}

impl OwnedHandleGuard {
    pub(crate) fn try_acquire(counter: &Arc<HandleCounter>, limit: u64) -> Option<Self> {
        let ok = counter
            .0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (u64::from(count) < limit).then(|| count + 1)
            })
            .is_ok();
        ok.then(|| Self {
            counter: Arc::clone(counter),
        })
    }
}

impl Drop for OwnedHandleGuard {
    fn drop(&mut self) {
        self.counter.release();
    }
}

pub(crate) fn parse_tls_config(
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<Arc<ServerConfig>, HttpServerErr> {
    let mut cert_slice = cert_pem;
    let certs = rustls_pemfile::certs(&mut cert_slice)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| HttpServerErr::InvalidTls(format!("invalid certificate PEM: {e}")))?;
    if certs.is_empty() {
        return Err(HttpServerErr::InvalidTls(
            "no certificates found in PEM".to_string(),
        ));
    }
    let mut key_slice = key_pem;
    let key_der = rustls_pemfile::private_key(&mut key_slice)
        .map_err(|e| HttpServerErr::InvalidTls(format!("invalid private key PEM: {e}")))?
        .ok_or_else(|| HttpServerErr::InvalidTls("no private key found in PEM".to_string()))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| HttpServerErr::InvalidTls(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(certs, key_der)
        .map_err(|e| HttpServerErr::InvalidTls(e.to_string()))?;
    Ok(Arc::new(config))
}

pub(crate) fn format_sse_event(event: Option<&str>, id: Option<&str>, data: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 32);
    if let Some(ev) = event {
        let clean: String = ev.chars().filter(|&c| c != '\r' && c != '\n').collect();
        if !clean.is_empty() {
            out.extend_from_slice(b"event: ");
            out.extend_from_slice(clean.as_bytes());
            out.push(b'\n');
        }
    }
    if let Some(id_val) = id {
        let clean: String = id_val
            .chars()
            .filter(|&c| c != '\r' && c != '\n' && c != '\0')
            .collect();
        if !clean.is_empty() {
            out.extend_from_slice(b"id: ");
            out.extend_from_slice(clean.as_bytes());
            out.push(b'\n');
        }
    }
    if data.is_empty() {
        out.extend_from_slice(b"data:\n");
    } else {
        for line in data.split('\n') {
            let trimmed = line.strip_suffix('\r').unwrap_or(line);
            out.extend_from_slice(b"data: ");
            out.extend_from_slice(trimmed.as_bytes());
            out.push(b'\n');
        }
    }
    out.push(b'\n');
    out
}

pub(crate) fn validate_outgoing_headers(headers: &[(String, String)]) -> Result<(), HttpServerErr> {
    if headers.len() as u64 > MO_LIMIT_HTTP_SERVER_HEADERS {
        return Err(HttpServerErr::ProtocolError(
            "too many response headers".to_string(),
        ));
    }
    for (name, value) in headers {
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b > 0x20 && b < 0x7f && b != b':' && b != b'\r' && b != b'\n')
        {
            return Err(HttpServerErr::ProtocolError(format!(
                "invalid response header name: {name}"
            )));
        }
        if value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err(HttpServerErr::ProtocolError(format!(
                "invalid response header value for {name}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_status(status: i64) -> Result<u16, HttpServerErr> {
    if !(100..=599).contains(&status) {
        return Err(HttpServerErr::ProtocolError(format!(
            "invalid HTTP status code: {status}"
        )));
    }
    Ok(status as u16)
}

fn status_reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "OK",
    }
}

fn percent_decode(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        if plus_as_space && bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_request_target(target: &str) -> Result<(String, Vec<(String, String)>), HttpServerErr> {
    if target.is_empty() || (!target.starts_with('/') && target != "*") {
        return Err(HttpServerErr::ProtocolError(
            "invalid request target".to_string(),
        ));
    }
    let (raw_path, raw_query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };
    let mut query = Vec::new();
    if let Some(q) = raw_query
        && !q.is_empty()
    {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = match pair.split_once('=') {
                Some((k, v)) => (percent_decode(k, true), percent_decode(v, true)),
                None => (percent_decode(pair, true), String::new()),
            };
            query.push((k, v));
        }
    }
    Ok((raw_path.to_owned(), query))
}

pub(crate) enum ConnStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
}

impl ConnStream {
    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(s) => s,
            Self::Tls(t) => &t.sock,
        }
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) {
        let _ = self.tcp().set_read_timeout(timeout);
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) {
        let _ = self.tcp().set_write_timeout(timeout);
    }

    fn shutdown(&mut self) {
        if let Self::Tls(t) = self {
            t.conn.send_close_notify();
            let _ = t.conn.write_tls(&mut t.sock);
        }
        let _ = self.tcp().shutdown(Shutdown::Both);
    }

    fn read_slice(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(t) => t.read(buf),
        }
    }

    fn write_all_stream(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.write_all(bytes),
            Self::Tls(t) => t.write_all(bytes),
        }
    }

    fn flush_stream(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(t) => t.flush(),
        }
    }
}

pub struct HttpListenerPool {
    listeners: Mutex<HashMap<(String, u16), TcpListener>>,
}

impl HttpListenerPool {
    #[must_use]
    pub fn new() -> Self {
        Self {
            listeners: Mutex::new(HashMap::new()),
        }
    }

    pub fn clear(&self) {
        self.listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    pub(crate) fn get_or_bind(
        &self,
        host: &str,
        port: u16,
    ) -> Result<(TcpListener, u16), HttpServerErr> {
        let mut guard = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if port != 0
            && let Some(existing) = guard.get(&(host.to_owned(), port))
            && let Ok(cloned) = existing.try_clone()
        {
            return Ok((cloned, port));
        }
        let listener = TcpListener::bind((host, port)).map_err(|e| match e.kind() {
            ErrorKind::AddrInUse => HttpServerErr::AddressInUse(host.to_owned(), i64::from(port)),
            ErrorKind::PermissionDenied => {
                HttpServerErr::BindDenied(host.to_owned(), i64::from(port))
            }
            _ => HttpServerErr::IoError(e.to_string()),
        })?;
        listener
            .set_nonblocking(true)
            .map_err(|e| HttpServerErr::IoError(e.to_string()))?;
        let bound_port = listener
            .local_addr()
            .map_err(|e| HttpServerErr::IoError(e.to_string()))?
            .port();
        if let Ok(saved) = listener.try_clone() {
            guard.insert((host.to_owned(), bound_port), saved);
        }
        Ok((listener, bound_port))
    }
}

impl Default for HttpListenerPool {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) struct RealListenerInner {
    listener: Mutex<TcpListener>,
    port: u16,
    tls: Option<Arc<ServerConfig>>,
    max_body_bytes: usize,
    idle_timeout_ms: u64,
    closed: AtomicBool,
    drain: Option<Arc<AtomicBool>>,
    connections: Arc<HandleCounter>,
    _listener_guard: OwnedHandleGuard,
}

impl RealListenerInner {
    #[expect(
        clippy::too_many_arguments,
        reason = "HTTP listener binding takes explicit address, TLS, limits, accounting, pool, and drain state"
    )]
    pub(crate) fn bind(
        host: &str,
        port: u16,
        tls: Option<Arc<ServerConfig>>,
        max_body_bytes: usize,
        idle_timeout_ms: u64,
        listener_guard: OwnedHandleGuard,
        connections: Arc<HandleCounter>,
        listener_pool: Option<&Arc<HttpListenerPool>>,
        drain: Option<Arc<AtomicBool>>,
    ) -> Result<Self, HttpServerErr> {
        let (listener, bound_port) = if let Some(pool) = listener_pool {
            pool.get_or_bind(host, port)?
        } else {
            let listener = TcpListener::bind((host, port)).map_err(|e| match e.kind() {
                ErrorKind::AddrInUse => {
                    HttpServerErr::AddressInUse(host.to_owned(), i64::from(port))
                }
                ErrorKind::PermissionDenied => {
                    HttpServerErr::BindDenied(host.to_owned(), i64::from(port))
                }
                _ => HttpServerErr::IoError(e.to_string()),
            })?;
            listener
                .set_nonblocking(true)
                .map_err(|e| HttpServerErr::IoError(e.to_string()))?;
            let bound_port = listener
                .local_addr()
                .map_err(|e| HttpServerErr::IoError(e.to_string()))?
                .port();
            (listener, bound_port)
        };
        Ok(Self {
            listener: Mutex::new(listener),
            port: bound_port,
            tls,
            max_body_bytes,
            idle_timeout_ms,
            closed: AtomicBool::new(false),
            drain,
            connections,
            _listener_guard: listener_guard,
        })
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    pub(crate) fn accept_one(
        &self,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<RealExchangeInner, HttpServerErr> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.closed.load(Ordering::Acquire)
                || cancel.load(Ordering::Acquire)
                || self
                    .drain
                    .as_ref()
                    .is_some_and(|d| d.load(Ordering::Acquire))
            {
                return Err(HttpServerErr::ConnectionClosed);
            }
            let accepted = {
                let guard = self
                    .listener
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.accept()
            };
            match accepted {
                Ok((stream, peer)) => {
                    let Some(conn_guard) = OwnedHandleGuard::try_acquire(
                        &self.connections,
                        MO_LIMIT_HTTP_SERVER_CONNECTIONS,
                    ) else {
                        drop(stream);
                        return Err(HttpServerErr::TooManyConnections);
                    };
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_nodelay(true);
                    let conn_stream = match &self.tls {
                        Some(cfg) => handshake_tls(stream, cfg, cancel)?,
                        None => ConnStream::Plain(stream),
                    };
                    return Ok(RealExchangeInner::new(
                        conn_stream,
                        peer.to_string(),
                        self.max_body_bytes,
                        self.idle_timeout_ms,
                        conn_guard,
                        self.drain.clone(),
                    ));
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(HttpServerErr::TimedOut);
                    }
                    let rem = deadline.saturating_duration_since(now);
                    std::thread::sleep(rem.min(Duration::from_millis(POLL_SLICE_MS)));
                }
                Err(e) => return Err(HttpServerErr::IoError(e.to_string())),
            }
        }
    }
}

fn handshake_tls(
    mut stream: TcpStream,
    cfg: &Arc<ServerConfig>,
    cancel: &AtomicBool,
) -> Result<ConnStream, HttpServerErr> {
    let mut conn = ServerConnection::new(Arc::clone(cfg))
        .map_err(|e| HttpServerErr::InvalidTls(e.to_string()))?;
    conn.set_buffer_limit(Some(TLS_RECORD_BUF_LIMIT));
    let deadline = Instant::now() + Duration::from_millis(MO_LIMIT_HTTP_SERVER_TLS_HANDSHAKE_MS);
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(HttpServerErr::ConnectionClosed);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(HttpServerErr::TimedOut);
        }
        let slice = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(50));
        let _ = stream.set_read_timeout(Some(slice));
        let _ = stream.set_write_timeout(Some(slice));
        if !conn.is_handshaking() {
            break;
        }
        match conn.complete_io(&mut stream) {
            Ok(_) => {
                if !conn.is_handshaking() {
                    break;
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                return Err(HttpServerErr::ConnectionClosed);
            }
            Err(e) => return Err(HttpServerErr::InvalidTls(e.to_string())),
        }
    }
    Ok(ConnStream::Tls(Box::new(StreamOwned::new(conn, stream))))
}

#[derive(Clone)]
struct ParsedHead {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    keep_alive: bool,
    framing: BodyFraming,
    expect_continue: bool,
}

#[derive(Clone, Copy)]
enum BodyFraming {
    Empty,
    ContentLength(usize),
    Chunked,
}

enum ChunkedState {
    SizeLine,
    Data { remaining: usize },
    DataCrLf,
    Trailers,
    Done,
}

enum BodyReadMode {
    Eof,
    Fixed { remaining: usize },
    Chunked(ChunkedState),
    Buffered { data: Vec<u8>, pos: usize },
}

enum ExchangePhase {
    Ready,
    ReadingBody {
        head: ParsedHead,
        head_delivered: bool,
        reader: BodyReadMode,
    },
    AwaitingResponse {
        head: ParsedHead,
        buffered_body: Vec<u8>,
    },
    StreamingResponse {
        keep_alive: bool,
    },
    Upgraded,
    Closed,
}

pub(crate) struct RealExchangeInner {
    stream: Option<ConnStream>,
    buf: Vec<u8>,
    pos: usize,
    peer_addr: String,
    max_body_bytes: usize,
    idle_timeout_ms: u64,
    requests_served: u32,
    phase: ExchangePhase,
    drain: Option<Arc<AtomicBool>>,
    _conn_guard: OwnedHandleGuard,
}

impl RealExchangeInner {
    fn new(
        stream: ConnStream,
        peer_addr: String,
        max_body_bytes: usize,
        idle_timeout_ms: u64,
        conn_guard: OwnedHandleGuard,
        drain: Option<Arc<AtomicBool>>,
    ) -> Self {
        Self {
            stream: Some(stream),
            buf: Vec::with_capacity(4096),
            pos: 0,
            peer_addr,
            max_body_bytes,
            idle_timeout_ms,
            requests_served: 0,
            phase: ExchangePhase::Ready,
            drain,
            _conn_guard: conn_guard,
        }
    }

    fn compact_buf(&mut self) {
        if self.pos > 0 {
            if self.pos >= self.buf.len() {
                self.buf.clear();
            } else {
                self.buf.drain(..self.pos);
            }
            self.pos = 0;
        }
    }

    fn read_more(
        &mut self,
        deadline: Instant,
        cancel: &AtomicBool,
        first_byte_idle: bool,
    ) -> Result<usize, HttpServerErr> {
        let Some(stream) = self.stream.as_mut() else {
            return Err(HttpServerErr::ConnectionClosed);
        };
        let mut tmp = [0u8; 8192];
        loop {
            if cancel.load(Ordering::Acquire)
                || (first_byte_idle
                    && self.requests_served > 0
                    && self
                        .drain
                        .as_ref()
                        .is_some_and(|d| d.load(Ordering::Acquire)))
            {
                return Err(HttpServerErr::ConnectionClosed);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(if first_byte_idle {
                    HttpServerErr::ConnectionClosed
                } else {
                    HttpServerErr::TimedOut
                });
            }
            let slice = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(50));
            stream.set_read_timeout(Some(slice));
            match stream.read_slice(&mut tmp) {
                Ok(0) => return Ok(0),
                Ok(n) => {
                    self.buf.extend_from_slice(&tmp[..n]);
                    return Ok(n);
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::ConnectionReset
                            | ErrorKind::BrokenPipe
                            | ErrorKind::UnexpectedEof
                    ) =>
                {
                    return Err(HttpServerErr::ConnectionClosed);
                }
                Err(e) => return Err(HttpServerErr::IoError(e.to_string())),
            }
        }
    }

    fn parse_next_head(&mut self, cancel: &AtomicBool) -> Result<ParsedHead, HttpServerErr> {
        self.compact_buf();
        let is_subsequent = self.requests_served > 0;
        let idle_deadline = Instant::now() + Duration::from_millis(self.idle_timeout_ms);
        let mut header_deadline: Option<Instant> = None;

        loop {
            if let Some(end) = find_crlf_crlf(&self.buf[self.pos..]) {
                let raw = self.buf[self.pos..self.pos + end].to_vec();
                self.pos += end + 4;
                return decode_head(&raw, self.requests_served);
            }
            if self.buf.len().saturating_sub(self.pos) > MO_LIMIT_HTTP_SERVER_HEADER_BYTES as usize
            {
                self.close_stream();
                return Err(HttpServerErr::ProtocolError(
                    "HTTP request headers exceed limit".to_string(),
                ));
            }
            let waiting_idle = is_subsequent && self.buf.len() == self.pos;
            let deadline = if waiting_idle {
                idle_deadline
            } else {
                *header_deadline.get_or_insert_with(|| {
                    Instant::now() + Duration::from_millis(MO_LIMIT_HTTP_SERVER_HEADER_TIMEOUT_MS)
                })
            };
            let n = self.read_more(deadline, cancel, waiting_idle)?;
            if n == 0 {
                self.close_stream();
                return Err(HttpServerErr::ConnectionClosed);
            }
        }
    }

    fn send_continue_if_needed(&mut self, head: &ParsedHead) -> Result<(), HttpServerErr> {
        if !head.expect_continue {
            return Ok(());
        }
        let Some(stream) = self.stream.as_mut() else {
            return Err(HttpServerErr::ConnectionClosed);
        };
        stream.set_write_timeout(Some(Duration::from_millis(
            MO_LIMIT_HTTP_SERVER_HEADER_TIMEOUT_MS,
        )));
        stream
            .write_all_stream(b"HTTP/1.1 100 Continue\r\n\r\n")
            .and_then(|()| stream.flush_stream())
            .map_err(|_| HttpServerErr::ConnectionClosed)
    }

    pub(crate) fn read_request(
        &mut self,
        cancel: &AtomicBool,
    ) -> Result<ParsedRequest, HttpServerErr> {
        if let ExchangePhase::ReadingBody {
            head,
            head_delivered,
            ..
        } = &mut self.phase
        {
            if !*head_delivered {
                *head_delivered = true;
                return Ok(ParsedRequest {
                    method: head.method.clone(),
                    path: head.path.clone(),
                    query: head.query.clone(),
                    headers: head.headers.clone(),
                    body: Vec::new(),
                    peer: self.peer_addr.clone(),
                });
            }
            return Err(HttpServerErr::ProtocolError(
                "request already read; finish streaming body before reading next".to_string(),
            ));
        }
        if !matches!(self.phase, ExchangePhase::Ready) {
            return Err(HttpServerErr::ConnectionClosed);
        }
        let head = self.parse_next_head(cancel)?;
        self.send_continue_if_needed(&head)?;

        if let BodyFraming::ContentLength(len) = head.framing
            && len > self.max_body_bytes
        {
            let mut non_ka = head;
            non_ka.keep_alive = false;
            self.phase = ExchangePhase::AwaitingResponse {
                head: non_ka,
                buffered_body: Vec::new(),
            };
            return Err(HttpServerErr::BodyTooLarge(self.max_body_bytes as i64));
        }

        let mut reader = match head.framing {
            BodyFraming::Empty => BodyReadMode::Eof,
            BodyFraming::ContentLength(n) => BodyReadMode::Fixed { remaining: n },
            BodyFraming::Chunked => BodyReadMode::Chunked(ChunkedState::SizeLine),
        };
        let deadline = Instant::now() + Duration::from_millis(self.idle_timeout_ms.max(15_000));
        let mut body = Vec::new();
        loop {
            let chunk = self.read_from_mode(&mut reader, 65536, deadline, cancel)?;
            match chunk {
                Some(bytes) => {
                    if body.len().saturating_add(bytes.len()) > self.max_body_bytes {
                        let mut non_ka = head;
                        non_ka.keep_alive = false;
                        self.phase = ExchangePhase::AwaitingResponse {
                            head: non_ka,
                            buffered_body: Vec::new(),
                        };
                        return Err(HttpServerErr::BodyTooLarge(self.max_body_bytes as i64));
                    }
                    body.extend_from_slice(&bytes);
                }
                None => break,
            }
        }
        let result = ParsedRequest {
            method: head.method.clone(),
            path: head.path.clone(),
            query: head.query.clone(),
            headers: head.headers.clone(),
            body: body.clone(),
            peer: self.peer_addr.clone(),
        };
        self.phase = ExchangePhase::AwaitingResponse {
            head,
            buffered_body: body,
        };
        Ok(result)
    }

    pub(crate) fn open_body_reader(&mut self, cancel: &AtomicBool) -> Result<(), HttpServerErr> {
        match &mut self.phase {
            ExchangePhase::Ready => {
                let head = self.parse_next_head(cancel)?;
                self.send_continue_if_needed(&head)?;
                let reader = match head.framing {
                    BodyFraming::Empty => BodyReadMode::Eof,
                    BodyFraming::ContentLength(n) => BodyReadMode::Fixed { remaining: n },
                    BodyFraming::Chunked => BodyReadMode::Chunked(ChunkedState::SizeLine),
                };
                self.phase = ExchangePhase::ReadingBody {
                    head,
                    head_delivered: false,
                    reader,
                };
                Ok(())
            }
            ExchangePhase::AwaitingResponse { .. } => {
                let old = std::mem::replace(&mut self.phase, ExchangePhase::Closed);
                if let ExchangePhase::AwaitingResponse {
                    head,
                    buffered_body,
                } = old
                {
                    let reader = if buffered_body.is_empty() {
                        BodyReadMode::Eof
                    } else {
                        BodyReadMode::Buffered {
                            data: buffered_body,
                            pos: 0,
                        }
                    };
                    self.phase = ExchangePhase::ReadingBody {
                        head,
                        head_delivered: true,
                        reader,
                    };
                }
                Ok(())
            }
            ExchangePhase::ReadingBody { .. } => Ok(()),
            ExchangePhase::StreamingResponse { .. } | ExchangePhase::Upgraded => {
                Err(HttpServerErr::AlreadyResponded)
            }
            ExchangePhase::Closed => Err(HttpServerErr::ConnectionClosed),
        }
    }

    pub(crate) fn next_body_chunk(
        &mut self,
        max_bytes: usize,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<Option<Vec<u8>>, HttpServerErr> {
        let limit = max_bytes.clamp(1, MO_LIMIT_HTTP_SERVER_BODY_BYTES as usize);
        let deadline = Instant::now() + timeout;
        let old = std::mem::replace(&mut self.phase, ExchangePhase::Closed);
        let ExchangePhase::ReadingBody {
            head,
            head_delivered,
            mut reader,
        } = old
        else {
            self.phase = old;
            return Err(HttpServerErr::ConnectionClosed);
        };
        let res = self.read_from_mode(&mut reader, limit, deadline, cancel);
        match res {
            Ok(Some(bytes)) => {
                self.phase = ExchangePhase::ReadingBody {
                    head,
                    head_delivered,
                    reader,
                };
                Ok(Some(bytes))
            }
            Ok(None) => {
                self.phase = ExchangePhase::AwaitingResponse {
                    head,
                    buffered_body: Vec::new(),
                };
                Ok(None)
            }
            Err(err) => {
                if matches!(err, HttpServerErr::TimedOut) {
                    self.phase = ExchangePhase::ReadingBody {
                        head,
                        head_delivered,
                        reader,
                    };
                } else {
                    self.close_stream();
                }
                Err(err)
            }
        }
    }

    fn read_from_mode(
        &mut self,
        mode: &mut BodyReadMode,
        max_bytes: usize,
        deadline: Instant,
        cancel: &AtomicBool,
    ) -> Result<Option<Vec<u8>>, HttpServerErr> {
        match mode {
            BodyReadMode::Eof => Ok(None),
            BodyReadMode::Buffered { data, pos } => {
                if *pos >= data.len() {
                    *mode = BodyReadMode::Eof;
                    return Ok(None);
                }
                let take = (data.len() - *pos).min(max_bytes);
                let out = data[*pos..*pos + take].to_vec();
                *pos += take;
                Ok(Some(out))
            }
            BodyReadMode::Fixed { remaining } => {
                if *remaining == 0 {
                    *mode = BodyReadMode::Eof;
                    return Ok(None);
                }
                while self.pos == self.buf.len() {
                    self.compact_buf();
                    let n = self.read_more(deadline, cancel, false)?;
                    if n == 0 {
                        return Err(HttpServerErr::ConnectionClosed);
                    }
                }
                let avail = self.buf.len() - self.pos;
                let take = avail.min(*remaining).min(max_bytes);
                let out = self.buf[self.pos..self.pos + take].to_vec();
                self.pos += take;
                *remaining -= take;
                if *remaining == 0 {
                    *mode = BodyReadMode::Eof;
                }
                Ok(Some(out))
            }
            BodyReadMode::Chunked(state) => {
                let mut state_local = std::mem::replace(state, ChunkedState::Done);
                let res = self.step_chunked(&mut state_local, max_bytes, deadline, cancel);
                *state = state_local;
                if matches!(state, ChunkedState::Done) {
                    *mode = BodyReadMode::Eof;
                }
                res
            }
        }
    }

    fn read_line_crlf(
        &mut self,
        deadline: Instant,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, HttpServerErr> {
        loop {
            if let Some(rel) = find_crlf(&self.buf[self.pos..]) {
                let line = self.buf[self.pos..self.pos + rel].to_vec();
                self.pos += rel + 2;
                return Ok(line);
            }
            if self.buf.len().saturating_sub(self.pos) > MAX_CHUNK_LINE_BYTES {
                return Err(HttpServerErr::ProtocolError(
                    "chunk header line too long".to_string(),
                ));
            }
            self.compact_buf();
            let n = self.read_more(deadline, cancel, false)?;
            if n == 0 {
                return Err(HttpServerErr::ConnectionClosed);
            }
        }
    }

    fn step_chunked(
        &mut self,
        state: &mut ChunkedState,
        max_bytes: usize,
        deadline: Instant,
        cancel: &AtomicBool,
    ) -> Result<Option<Vec<u8>>, HttpServerErr> {
        loop {
            match state {
                ChunkedState::Done => return Ok(None),
                ChunkedState::SizeLine => {
                    let line = self.read_line_crlf(deadline, cancel)?;
                    let line_str = std::str::from_utf8(&line)
                        .map_err(|_| HttpServerErr::ProtocolError("non-UTF8 chunk size".into()))?;
                    let hex_part = line_str.split(';').next().unwrap_or("").trim();
                    let size = usize::from_str_radix(hex_part, 16)
                        .map_err(|_| HttpServerErr::ProtocolError("invalid chunk size".into()))?;
                    if size == 0 {
                        *state = ChunkedState::Trailers;
                    } else {
                        *state = ChunkedState::Data { remaining: size };
                    }
                }
                ChunkedState::Data { remaining } => {
                    while self.pos == self.buf.len() {
                        self.compact_buf();
                        let n = self.read_more(deadline, cancel, false)?;
                        if n == 0 {
                            return Err(HttpServerErr::ConnectionClosed);
                        }
                    }
                    let avail = self.buf.len() - self.pos;
                    let take = avail.min(*remaining).min(max_bytes);
                    let out = self.buf[self.pos..self.pos + take].to_vec();
                    self.pos += take;
                    *remaining -= take;
                    if *remaining == 0 {
                        *state = ChunkedState::DataCrLf;
                    }
                    return Ok(Some(out));
                }
                ChunkedState::DataCrLf => {
                    let line = self.read_line_crlf(deadline, cancel)?;
                    if !line.is_empty() {
                        return Err(HttpServerErr::ProtocolError(
                            "expected CRLF after chunk".to_string(),
                        ));
                    }
                    *state = ChunkedState::SizeLine;
                }
                ChunkedState::Trailers => {
                    let line = self.read_line_crlf(deadline, cancel)?;
                    if line.is_empty() {
                        *state = ChunkedState::Done;
                        return Ok(None);
                    }
                }
            }
        }
    }

    fn take_awaiting_head(&mut self) -> Result<ParsedHead, HttpServerErr> {
        match &self.phase {
            ExchangePhase::AwaitingResponse { .. } => {
                let old = std::mem::replace(&mut self.phase, ExchangePhase::Closed);
                if let ExchangePhase::AwaitingResponse { head, .. } = old {
                    Ok(head)
                } else {
                    Err(HttpServerErr::ConnectionClosed)
                }
            }
            ExchangePhase::ReadingBody { .. } => {
                let old = std::mem::replace(&mut self.phase, ExchangePhase::Closed);
                if let ExchangePhase::ReadingBody { head, reader, .. } = old {
                    let mut h = head;
                    if !matches!(reader, BodyReadMode::Eof) {
                        h.keep_alive = false;
                    }
                    Ok(h)
                } else {
                    Err(HttpServerErr::ConnectionClosed)
                }
            }
            ExchangePhase::Ready => Err(HttpServerErr::ProtocolError(
                "must read request before responding".to_string(),
            )),
            ExchangePhase::StreamingResponse { .. } | ExchangePhase::Upgraded => {
                Err(HttpServerErr::AlreadyResponded)
            }
            ExchangePhase::Closed => Err(HttpServerErr::ConnectionClosed),
        }
    }

    pub(crate) fn write_response(
        &mut self,
        status: i64,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<(), HttpServerErr> {
        let code = validate_status(status)?;
        validate_outgoing_headers(headers)?;
        let head = self.take_awaiting_head()?;
        let can_keep_alive = head.keep_alive
            && u64::from(self.requests_served + 1) < MO_LIMIT_HTTP_SERVER_KEEPALIVE_REQUESTS
            && !header_requests_close(headers);

        let no_body = code == 204 || code == 304 || head.method == "HEAD";
        let mut wire = Vec::with_capacity(256 + if no_body { 0 } else { body.len() });
        wire.extend_from_slice(format!("HTTP/1.1 {code} {}\r\n", status_reason(code)).as_bytes());
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("content-length")
                || k.eq_ignore_ascii_case("transfer-encoding")
                || k.eq_ignore_ascii_case("connection")
            {
                continue;
            }
            wire.extend_from_slice(k.as_bytes());
            wire.extend_from_slice(b": ");
            wire.extend_from_slice(v.as_bytes());
            wire.extend_from_slice(b"\r\n");
        }
        if code != 204 && code != 304 {
            wire.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
        }
        wire.extend_from_slice(if can_keep_alive {
            b"Connection: keep-alive\r\n\r\n"
        } else {
            b"Connection: close\r\n\r\n"
        });
        if !no_body {
            wire.extend_from_slice(body);
        }

        self.write_and_flush(&wire)?;
        self.requests_served += 1;
        if can_keep_alive {
            self.phase = ExchangePhase::Ready;
        } else {
            self.close_stream();
        }
        Ok(())
    }

    pub(crate) fn start_stream(
        &mut self,
        status: i64,
        headers: &[(String, String)],
    ) -> Result<(), HttpServerErr> {
        let code = validate_status(status)?;
        validate_outgoing_headers(headers)?;
        let head = self.take_awaiting_head()?;
        let can_keep_alive = head.keep_alive
            && u64::from(self.requests_served + 1) < MO_LIMIT_HTTP_SERVER_KEEPALIVE_REQUESTS
            && !header_requests_close(headers);

        let mut wire = Vec::with_capacity(256);
        wire.extend_from_slice(format!("HTTP/1.1 {code} {}\r\n", status_reason(code)).as_bytes());
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("content-length")
                || k.eq_ignore_ascii_case("transfer-encoding")
                || k.eq_ignore_ascii_case("connection")
            {
                continue;
            }
            wire.extend_from_slice(k.as_bytes());
            wire.extend_from_slice(b": ");
            wire.extend_from_slice(v.as_bytes());
            wire.extend_from_slice(b"\r\n");
        }
        wire.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
        wire.extend_from_slice(if can_keep_alive {
            b"Connection: keep-alive\r\n\r\n"
        } else {
            b"Connection: close\r\n\r\n"
        });
        self.write_and_flush(&wire)?;
        self.phase = ExchangePhase::StreamingResponse {
            keep_alive: can_keep_alive,
        };
        Ok(())
    }

    pub(crate) fn write_stream_chunk(&mut self, data: &[u8]) -> Result<(), HttpServerErr> {
        if !matches!(self.phase, ExchangePhase::StreamingResponse { .. }) {
            return Err(HttpServerErr::ConnectionClosed);
        }
        if data.is_empty() {
            return Ok(());
        }
        let mut wire = Vec::with_capacity(data.len() + 24);
        wire.extend_from_slice(format!("{:x}\r\n", data.len()).as_bytes());
        wire.extend_from_slice(data);
        wire.extend_from_slice(b"\r\n");
        self.write_and_flush(&wire)
    }

    pub(crate) fn finish_stream(&mut self) -> Result<(), HttpServerErr> {
        let ExchangePhase::StreamingResponse { keep_alive } = self.phase else {
            return Err(HttpServerErr::ConnectionClosed);
        };
        self.write_and_flush(b"0\r\n\r\n")?;
        self.requests_served += 1;
        if keep_alive {
            self.phase = ExchangePhase::Ready;
        } else {
            self.close_stream();
        }
        Ok(())
    }

    pub(crate) fn start_sse(&mut self, headers: &[(String, String)]) -> Result<(), HttpServerErr> {
        validate_outgoing_headers(headers)?;
        let _head = self.take_awaiting_head()?;
        let mut wire = Vec::with_capacity(256);
        wire.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
        let mut has_ct = false;
        let mut has_cc = false;
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("content-length")
                || k.eq_ignore_ascii_case("transfer-encoding")
                || k.eq_ignore_ascii_case("connection")
            {
                continue;
            }
            if k.eq_ignore_ascii_case("content-type") {
                has_ct = true;
            }
            if k.eq_ignore_ascii_case("cache-control") {
                has_cc = true;
            }
            wire.extend_from_slice(k.as_bytes());
            wire.extend_from_slice(b": ");
            wire.extend_from_slice(v.as_bytes());
            wire.extend_from_slice(b"\r\n");
        }
        if !has_ct {
            wire.extend_from_slice(b"Content-Type: text/event-stream\r\n");
        }
        if !has_cc {
            wire.extend_from_slice(b"Cache-Control: no-cache\r\n");
        }
        wire.extend_from_slice(b"Connection: close\r\n\r\n");
        self.write_and_flush(&wire)?;
        self.phase = ExchangePhase::Upgraded;
        Ok(())
    }

    pub(crate) fn write_sse_bytes(&mut self, bytes: &[u8]) -> Result<(), HttpServerErr> {
        if !matches!(self.phase, ExchangePhase::Upgraded) {
            return Err(HttpServerErr::ConnectionClosed);
        }
        self.write_and_flush(bytes)
    }

    pub(crate) fn upgrade_ws(&mut self) -> Result<RealWsInner, HttpServerErr> {
        let head = self.take_awaiting_head()?;
        let Some(accept) = websocket::accept_key(&head.method, &head.headers) else {
            self.phase = ExchangePhase::AwaitingResponse {
                head,
                buffered_body: Vec::new(),
            };
            return Err(HttpServerErr::ProtocolError(
                "invalid WebSocket upgrade request".to_string(),
            ));
        };
        let wire = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        self.write_and_flush(wire.as_bytes())?;
        self.phase = ExchangePhase::Upgraded;
        self.compact_buf();
        let leftover = std::mem::take(&mut self.buf);
        let Some(stream) = self.stream.take() else {
            return Err(HttpServerErr::ConnectionClosed);
        };
        let conn_guard = OwnedHandleGuard {
            counter: Arc::clone(&self._conn_guard.counter),
        };
        let _ = conn_guard.counter.0.fetch_add(1, Ordering::Relaxed);
        Ok(RealWsInner {
            stream: Some(stream),
            buf: leftover,
            framer: WebSocketFramer::default(),
            closed: false,
            _conn_guard: conn_guard,
        })
    }

    fn write_and_flush(&mut self, bytes: &[u8]) -> Result<(), HttpServerErr> {
        let Some(stream) = self.stream.as_mut() else {
            return Err(HttpServerErr::ConnectionClosed);
        };
        stream.set_write_timeout(Some(Duration::from_millis(
            self.idle_timeout_ms.max(15_000),
        )));
        stream
            .write_all_stream(bytes)
            .and_then(|()| stream.flush_stream())
            .map_err(|e| match e.kind() {
                ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof => {
                    HttpServerErr::ConnectionClosed
                }
                ErrorKind::TimedOut | ErrorKind::WouldBlock => HttpServerErr::TimedOut,
                _ => HttpServerErr::IoError(e.to_string()),
            })
    }

    pub(crate) fn close_stream(&mut self) {
        self.phase = ExchangePhase::Closed;
        if let Some(mut s) = self.stream.take() {
            s.shutdown();
        }
    }
}

impl Drop for RealExchangeInner {
    fn drop(&mut self) {
        self.close_stream();
    }
}

pub(crate) struct RealWsInner {
    stream: Option<ConnStream>,
    buf: Vec<u8>,
    framer: WebSocketFramer,
    closed: bool,
    _conn_guard: OwnedHandleGuard,
}

impl RealWsInner {
    pub(crate) fn receive(
        &mut self,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<WsMsg, HttpServerErr> {
        if self.closed {
            return Err(HttpServerErr::ConnectionClosed);
        }
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(step) = self.framer.step(&mut self.buf) {
                match step {
                    Step::Nothing | Step::Pong => continue,
                    Step::Ping(payload) => {
                        let pong = websocket::frame(PONG, &payload);
                        let _ = self.write_raw(&pong);
                        continue;
                    }
                    Step::Message { payload, is_binary } => {
                        if is_binary {
                            return Ok(WsMsg::Bytes(payload));
                        }
                        let text = String::from_utf8(payload).map_err(|_| {
                            HttpServerErr::ProtocolError("invalid UTF-8 WebSocket text".into())
                        })?;
                        return Ok(WsMsg::Text(text));
                    }
                    Step::Close {
                        reply_code,
                        hook_code,
                        reason,
                        protocol_error,
                    } => {
                        let _ = self.write_raw(&websocket::close_frame(reply_code));
                        self.close_transport();
                        if protocol_error {
                            return Err(HttpServerErr::ProtocolError(format!(
                                "websocket protocol error ({reply_code})"
                            )));
                        }
                        return Ok(WsMsg::Closed(i64::from(hook_code), reason));
                    }
                }
            }
            if cancel.load(Ordering::Acquire) {
                return Err(HttpServerErr::ConnectionClosed);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(HttpServerErr::TimedOut);
            }
            let slice = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(50));
            let Some(stream) = self.stream.as_mut() else {
                self.closed = true;
                return Err(HttpServerErr::ConnectionClosed);
            };
            stream.set_read_timeout(Some(slice));
            let mut tmp = [0u8; 8192];
            match stream.read_slice(&mut tmp) {
                Ok(0) => {
                    self.close_transport();
                    return Err(HttpServerErr::ConnectionClosed);
                }
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.close_transport();
                    return Err(HttpServerErr::ConnectionClosed);
                }
            }
        }
    }

    pub(crate) fn send_text(&mut self, text: &str) -> Result<(), HttpServerErr> {
        if self.closed {
            return Err(HttpServerErr::ConnectionClosed);
        }
        if text.len() as u64 > MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES {
            return Err(HttpServerErr::BodyTooLarge(
                MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES as i64,
            ));
        }
        self.write_raw(&websocket::frame(TEXT, text.as_bytes()))
    }

    pub(crate) fn send_bytes(&mut self, bytes: &[u8]) -> Result<(), HttpServerErr> {
        if self.closed {
            return Err(HttpServerErr::ConnectionClosed);
        }
        if bytes.len() as u64 > MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES {
            return Err(HttpServerErr::BodyTooLarge(
                MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES as i64,
            ));
        }
        self.write_raw(&websocket::frame(BINARY, bytes))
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
        self.write_raw(&websocket::frame(PING, bytes))
    }

    pub(crate) fn send_close(&mut self, code: i64, reason: &str) -> Result<(), HttpServerErr> {
        if self.closed {
            return Ok(());
        }
        let c = u16::try_from(code).unwrap_or(1000);
        let res = self.write_raw(&websocket::close_frame_with_reason(c, reason));
        self.close_transport();
        res
    }

    fn write_raw(&mut self, bytes: &[u8]) -> Result<(), HttpServerErr> {
        let Some(stream) = self.stream.as_mut() else {
            return Err(HttpServerErr::ConnectionClosed);
        };
        stream.set_write_timeout(Some(Duration::from_secs(15)));
        stream
            .write_all_stream(bytes)
            .and_then(|()| stream.flush_stream())
            .map_err(|_| HttpServerErr::ConnectionClosed)
    }

    fn close_transport(&mut self) {
        self.closed = true;
        if let Some(mut s) = self.stream.take() {
            s.shutdown();
        }
    }
}

impl Drop for RealWsInner {
    fn drop(&mut self) {
        self.close_transport();
    }
}

fn find_crlf_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
}

fn header_requests_close(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("connection")
            && v.split(',').any(|t| t.trim().eq_ignore_ascii_case("close"))
    })
}

fn decode_head(raw: &[u8], requests_served: u32) -> Result<ParsedHead, HttpServerErr> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| HttpServerErr::ProtocolError("non-UTF8 HTTP request head".to_string()))?;
    let mut lines = text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| HttpServerErr::ProtocolError("empty HTTP request".to_string()))?;
    let mut parts = request_line.split(' ');
    let method = parts
        .next()
        .filter(|m| !m.is_empty() && m.bytes().all(|b| b.is_ascii_uppercase() || b == b'-'))
        .ok_or_else(|| HttpServerErr::ProtocolError("invalid HTTP method".to_string()))?;
    let target = parts
        .next()
        .ok_or_else(|| HttpServerErr::ProtocolError("missing HTTP request target".to_string()))?;
    let version = parts
        .next()
        .ok_or_else(|| HttpServerErr::ProtocolError("missing HTTP version".to_string()))?;
    if parts.next().is_some() {
        return Err(HttpServerErr::ProtocolError(
            "malformed HTTP request line".to_string(),
        ));
    }
    let is_http_1_1 = match version {
        "HTTP/1.1" => true,
        "HTTP/1.0" => false,
        _ => {
            return Err(HttpServerErr::ProtocolError(format!(
                "unsupported HTTP version: {version}"
            )));
        }
    };

    let (path, query) = parse_request_target(target)?;

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut conn_close = false;
    let mut conn_keep_alive = false;
    let mut expect_continue = false;

    for line in lines {
        if headers.len() as u64 >= MO_LIMIT_HTTP_SERVER_HEADERS {
            return Err(HttpServerErr::ProtocolError(
                "HTTP header count exceeds limit".to_string(),
            ));
        }
        let Some((raw_name, raw_val)) = line.split_once(':') else {
            return Err(HttpServerErr::ProtocolError(
                "malformed HTTP header line".to_string(),
            ));
        };
        if raw_name.is_empty() || !raw_name.bytes().all(|b| b > 0x20 && b < 0x7f && b != b':') {
            return Err(HttpServerErr::ProtocolError(
                "invalid HTTP header name".to_string(),
            ));
        }
        let name = raw_name.to_ascii_lowercase();
        let val = raw_val.trim().to_owned();
        if name == "content-length" {
            let parsed = val.parse::<usize>().map_err(|_| {
                HttpServerErr::ProtocolError("invalid Content-Length header".to_string())
            })?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(HttpServerErr::ProtocolError(
                    "conflicting Content-Length headers".to_string(),
                ));
            }
            content_length = Some(parsed);
        } else if name == "transfer-encoding" {
            if val
                .split(',')
                .any(|t| t.trim().eq_ignore_ascii_case("chunked"))
            {
                is_chunked = true;
            }
        } else if name == "connection" {
            for tok in val.split(',') {
                let t = tok.trim();
                if t.eq_ignore_ascii_case("close") {
                    conn_close = true;
                } else if t.eq_ignore_ascii_case("keep-alive") {
                    conn_keep_alive = true;
                }
            }
        } else if name == "expect" && val.eq_ignore_ascii_case("100-continue") {
            expect_continue = true;
        }
        headers.push((name, val));
    }

    if is_chunked && content_length.is_some() {
        return Err(HttpServerErr::ProtocolError(
            "both Transfer-Encoding and Content-Length present".to_string(),
        ));
    }

    let framing = if is_chunked {
        BodyFraming::Chunked
    } else if let Some(len) = content_length
        && len > 0
    {
        BodyFraming::ContentLength(len)
    } else {
        BodyFraming::Empty
    };

    let keep_alive = if conn_close {
        false
    } else if is_http_1_1 {
        u64::from(requests_served) < MO_LIMIT_HTTP_SERVER_KEEPALIVE_REQUESTS
    } else {
        conn_keep_alive && u64::from(requests_served) < MO_LIMIT_HTTP_SERVER_KEEPALIVE_REQUESTS
    };

    Ok(ParsedHead {
        method: method.to_owned(),
        path,
        query,
        headers,
        keep_alive,
        framing,
        expect_continue,
    })
}
