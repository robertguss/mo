use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
#[cfg(unix)]
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

#[cfg(unix)]
use mio::Interest;
use mo_def::limits::{
    MO_LIMIT_HTTP_SERVER_BODY_BYTES, MO_LIMIT_HTTP_SERVER_CONNECTIONS,
    MO_LIMIT_HTTP_SERVER_HEADER_BYTES, MO_LIMIT_HTTP_SERVER_HEADER_TIMEOUT_MS,
    MO_LIMIT_HTTP_SERVER_HEADERS, MO_LIMIT_HTTP_SERVER_KEEPALIVE_REQUESTS,
    MO_LIMIT_HTTP_SERVER_LISTENERS, MO_LIMIT_HTTP_SERVER_TLS_HANDSHAKE_MS,
    MO_LIMIT_HTTP_SERVER_WRITE_TIMEOUT_MS, MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES,
    MO_LIMIT_MCP_CHUNKS,
};
use rustls::{ServerConfig, ServerConnection};

use crate::HandleCounter;
#[cfg(unix)]
use crate::reactor::ReactorControl;
use crate::websocket::{self, BINARY, MAX_WS_BUF_BYTES, PING, Step, TEXT, WebSocketFramer};

use super::{HttpServerErr, ParsedRequest};

const TLS_RECORD_BUF_LIMIT: usize = 64 << 10;
const MAX_CHUNK_LINE_BYTES: usize = 4096;
const TLS_STEP_BUDGET: usize = 16;
const BUF_SHRINK_THRESHOLD: usize = 16 * 1024;
const MAX_HTTP_SERVER_CHUNKS: usize = MO_LIMIT_MCP_CHUNKS as usize;

static NEXT_LISTENER_ID: AtomicU64 = AtomicU64::new(1);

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

fn split_sse_lines(data: &str) -> Vec<&str> {
    let bytes = data.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            lines.push(&data[start..i]);
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            start = i;
        } else if bytes[i] == b'\n' {
            lines.push(&data[start..i]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    lines.push(&data[start..]);
    lines
}

pub(crate) fn format_sse_event(event: Option<&str>, id: Option<&str>, data: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 32);
    if let Some(ev) = event {
        let clean: String = ev
            .chars()
            .filter(|&c| c != '\r' && c != '\n' && c != '\0')
            .collect();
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
        for line in split_sse_lines(data) {
            out.extend_from_slice(b"data: ");
            out.extend_from_slice(line.as_bytes());
            out.push(b'\n');
        }
    }
    out.push(b'\n');
    out
}

pub(crate) fn is_valid_tchar(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_'
            | b'`' | b'|' | b'~' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z'
    )
}

fn is_valid_header_value_byte(b: u8) -> bool {
    b == b'\t' || (0x20..=0x7e).contains(&b) || b >= 0x80
}

fn trim_ows(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && (bytes[start] == b' ' || bytes[start] == b'\t') {
        start += 1;
    }
    while end > start && (bytes[end - 1] == b' ' || bytes[end - 1] == b'\t') {
        end -= 1;
    }
    &s[start..end]
}

pub(crate) fn validate_outgoing_headers(headers: &[(String, String)]) -> Result<(), HttpServerErr> {
    if headers.len() as u64 > MO_LIMIT_HTTP_SERVER_HEADERS {
        return Err(HttpServerErr::ProtocolError(
            "too many response headers".to_string(),
        ));
    }
    for (name, value) in headers {
        if name.is_empty() || !name.bytes().all(is_valid_tchar) {
            return Err(HttpServerErr::ProtocolError(format!(
                "invalid response header name: {name}"
            )));
        }
        if !value.bytes().all(is_valid_header_value_byte) {
            return Err(HttpServerErr::ProtocolError(format!(
                "invalid response header value for {name}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_status(status: i64) -> Result<u16, HttpServerErr> {
    if !(200..=599).contains(&status) {
        return Err(HttpServerErr::ProtocolError(format!(
            "invalid HTTP status code: {status}"
        )));
    }
    Ok(status as u16)
}

fn status_reason(status: u16) -> &'static str {
    match status {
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
        426 => "Upgrade Required",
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
    if target.is_empty()
        || (!target.starts_with('/') && target != "*")
        || !target.bytes().all(|b| (0x21..=0x7e).contains(&b))
    {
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

#[cfg(unix)]
pub(crate) enum IoStep<T> {
    Ready(T),
    Wait(Interest),
    Yield,
    Closed,
    Err(HttpServerErr),
}

pub(crate) enum ConnStream {
    Plain(TcpStream),
    PendingTls {
        stream: TcpStream,
        cfg: Arc<ServerConfig>,
    },
    Tls {
        stream: TcpStream,
        conn: Box<ServerConnection>,
    },
}

impl ConnStream {
    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(s) | Self::PendingTls { stream: s, .. } | Self::Tls { stream: s, .. } => s,
        }
    }

    #[cfg(unix)]
    pub(crate) fn raw_fd(&self) -> RawFd {
        self.tcp().as_raw_fd()
    }

    pub(crate) fn needs_tls_handshake(&self) -> bool {
        match self {
            Self::Plain(_) => false,
            Self::PendingTls { .. } => true,
            Self::Tls { conn, .. } => conn.is_handshaking(),
        }
    }

    #[cfg(unix)]
    pub(crate) fn step_tls_handshake(&mut self) -> IoStep<()> {
        let Self::Tls { stream, conn } = self else {
            return IoStep::Ready(());
        };
        for _ in 0..TLS_STEP_BUDGET {
            if conn.wants_write() {
                match conn.write_tls(stream) {
                    Ok(0) => return IoStep::Closed,
                    Ok(_) => continue,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        let interest = if conn.wants_read() {
                            Interest::READABLE | Interest::WRITABLE
                        } else {
                            Interest::WRITABLE
                        };
                        return IoStep::Wait(interest);
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::BrokenPipe
                                | ErrorKind::ConnectionReset
                                | ErrorKind::UnexpectedEof
                        ) =>
                    {
                        return IoStep::Closed;
                    }
                    Err(e) => return IoStep::Err(HttpServerErr::InvalidTls(e.to_string())),
                }
            }
            if !conn.is_handshaking() {
                return IoStep::Ready(());
            }
            if conn.wants_read() {
                match conn.read_tls(stream) {
                    Ok(0) => return IoStep::Closed,
                    Ok(_) => {
                        if let Err(err) = conn.process_new_packets() {
                            let _ = conn.write_tls(stream);
                            return IoStep::Err(HttpServerErr::InvalidTls(err.to_string()));
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        let interest = if conn.wants_write() {
                            Interest::READABLE | Interest::WRITABLE
                        } else {
                            Interest::READABLE
                        };
                        return IoStep::Wait(interest);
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
                        return IoStep::Closed;
                    }
                    Err(e) => return IoStep::Err(HttpServerErr::InvalidTls(e.to_string())),
                }
            } else {
                return IoStep::Ready(());
            }
        }
        IoStep::Yield
    }

    #[cfg(unix)]
    pub(crate) fn step_read(&mut self, dst: &mut [u8]) -> IoStep<usize> {
        match self {
            Self::Plain(stream) => loop {
                match stream.read(dst) {
                    Ok(n) => return IoStep::Ready(n),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        return IoStep::Wait(Interest::READABLE);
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
                        return IoStep::Closed;
                    }
                    Err(e) => return IoStep::Err(HttpServerErr::IoError(e.to_string())),
                }
            },
            Self::PendingTls { .. } => {
                IoStep::Err(HttpServerErr::IoError("TLS handshake not completed".into()))
            }
            Self::Tls { stream, conn } => {
                for _ in 0..TLS_STEP_BUDGET {
                    match conn.reader().read(dst) {
                        Ok(n) => return IoStep::Ready(n),
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::UnexpectedEof
                                    | ErrorKind::ConnectionReset
                                    | ErrorKind::BrokenPipe
                            ) =>
                        {
                            return IoStep::Closed;
                        }
                        Err(e) => return IoStep::Err(HttpServerErr::IoError(e.to_string())),
                    }
                    if conn.wants_write() {
                        match conn.write_tls(stream) {
                            Ok(0) => return IoStep::Closed,
                            Ok(_) => continue,
                            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                                let interest = if conn.wants_read() {
                                    Interest::READABLE | Interest::WRITABLE
                                } else {
                                    Interest::WRITABLE
                                };
                                return IoStep::Wait(interest);
                            }
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    ErrorKind::BrokenPipe
                                        | ErrorKind::ConnectionReset
                                        | ErrorKind::UnexpectedEof
                                ) =>
                            {
                                return IoStep::Closed;
                            }
                            Err(e) => return IoStep::Err(HttpServerErr::IoError(e.to_string())),
                        }
                    }
                    match conn.read_tls(stream) {
                        Ok(0) => {
                            let _ = conn.process_new_packets();
                            return match conn.reader().read(dst) {
                                Ok(n) => IoStep::Ready(n),
                                Err(e) if e.kind() == ErrorKind::WouldBlock => IoStep::Ready(0),
                                Err(_) => IoStep::Closed,
                            };
                        }
                        Ok(_) => {
                            if let Err(err) = conn.process_new_packets() {
                                let _ = conn.write_tls(stream);
                                return IoStep::Err(HttpServerErr::IoError(err.to_string()));
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            let interest = if conn.wants_write() {
                                Interest::READABLE | Interest::WRITABLE
                            } else {
                                Interest::READABLE
                            };
                            return IoStep::Wait(interest);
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
                            return IoStep::Closed;
                        }
                        Err(e) => return IoStep::Err(HttpServerErr::IoError(e.to_string())),
                    }
                }
                IoStep::Yield
            }
        }
    }

    #[cfg(unix)]
    pub(crate) fn step_write_slice(&mut self, bytes: &[u8], written: &mut usize) -> IoStep<()> {
        match self {
            Self::Plain(stream) => {
                while *written < bytes.len() {
                    match stream.write(&bytes[*written..]) {
                        Ok(0) => return IoStep::Closed,
                        Ok(n) => *written += n,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            return IoStep::Wait(Interest::WRITABLE);
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::BrokenPipe
                                    | ErrorKind::ConnectionReset
                                    | ErrorKind::UnexpectedEof
                            ) =>
                        {
                            return IoStep::Closed;
                        }
                        Err(e) => return IoStep::Err(HttpServerErr::IoError(e.to_string())),
                    }
                }
                IoStep::Ready(())
            }
            Self::PendingTls { .. } => {
                IoStep::Err(HttpServerErr::IoError("TLS handshake not completed".into()))
            }
            Self::Tls { stream, conn } => {
                for _ in 0..TLS_STEP_BUDGET {
                    while conn.wants_write() {
                        match conn.write_tls(stream) {
                            Ok(0) => return IoStep::Closed,
                            Ok(_) => {}
                            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                                return IoStep::Wait(Interest::WRITABLE);
                            }
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    ErrorKind::BrokenPipe
                                        | ErrorKind::ConnectionReset
                                        | ErrorKind::UnexpectedEof
                                ) =>
                            {
                                return IoStep::Closed;
                            }
                            Err(e) => return IoStep::Err(HttpServerErr::IoError(e.to_string())),
                        }
                    }
                    if *written >= bytes.len() {
                        return IoStep::Ready(());
                    }
                    match conn.writer().write(&bytes[*written..]) {
                        Ok(0) => return IoStep::Closed,
                        Ok(n) => *written += n,
                        Err(e) => return IoStep::Err(HttpServerErr::IoError(e.to_string())),
                    }
                }
                IoStep::Yield
            }
        }
    }

    fn shutdown(&mut self) {
        if let Self::Tls { stream, conn } = self {
            conn.send_close_notify();
            let _ = conn.write_tls(stream);
        }
        let _ = self.tcp().shutdown(Shutdown::Both);
    }
}

struct PooledListener {
    tcp: TcpListener,
    last_gen: u64,
    old_closed: bool,
}

pub struct HttpListenerPool {
    listeners: Mutex<HashMap<(String, u16), PooledListener>>,
    current_gen: AtomicU64,
}

impl HttpListenerPool {
    #[must_use]
    pub fn new() -> Self {
        Self {
            listeners: Mutex::new(HashMap::new()),
            current_gen: AtomicU64::new(0),
        }
    }

    pub fn begin_generation(&self) -> u64 {
        let next = self.current_gen.fetch_add(1, Ordering::AcqRel) + 1;
        if next >= 2 {
            self.evict_older_than(next - 1);
        }
        next
    }

    pub fn evict_older_than(&self, min_gen: u64) {
        self.listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, entry| entry.last_gen >= min_gen);
    }

    pub fn clear(&self) {
        self.listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    pub fn retain_ports(&self, active_ports: &[u16]) {
        self.listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(_, port), _| active_ports.contains(port));
    }

    pub(crate) fn release_listener(&self, key: &(String, u16), bound_gen: u64) {
        let mut guard = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let cur_gen = self.current_gen.load(Ordering::Acquire);
        let has_cur_gen = guard.values().any(|entry| entry.last_gen >= cur_gen);
        let Some(entry) = guard.get_mut(key) else {
            return;
        };
        if entry.last_gen == bound_gen {
            if entry.last_gen == cur_gen || has_cur_gen {
                guard.remove(key);
            } else {
                entry.old_closed = true;
            }
        }
    }

    pub(crate) fn get_or_bind(
        &self,
        host: &str,
        addr: SocketAddr,
    ) -> Result<(TcpListener, u16, u64), HttpServerErr> {
        let port = addr.port();
        let mut guard = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let cur_gen = self.current_gen.load(Ordering::Acquire);
        let key_host = addr.ip().to_string();
        if port != 0
            && let Some(entry) = guard.get_mut(&(key_host.clone(), port))
            && let Ok(cloned) = entry.tcp.try_clone()
        {
            entry.last_gen = cur_gen;
            entry.old_closed = false;
            guard.retain(|_, e| !(e.last_gen < cur_gen && e.old_closed));
            return Ok((cloned, port, cur_gen));
        }
        if port == 0 {
            let reuse_key = guard
                .iter()
                .filter(|((h, _), entry)| h == &key_host && entry.last_gen < cur_gen)
                .map(|(k, _)| k.clone())
                .min_by_key(|(_, p)| *p);
            if let Some(key) = reuse_key
                && let Some(entry) = guard.get_mut(&key)
                && let Ok(cloned) = entry.tcp.try_clone()
            {
                entry.last_gen = cur_gen;
                entry.old_closed = false;
                guard.retain(|_, e| !(e.last_gen < cur_gen && e.old_closed));
                return Ok((cloned, key.1, cur_gen));
            }
        }
        let listener = TcpListener::bind(addr).map_err(|e| match e.kind() {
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
            let max_pooled = (MO_LIMIT_HTTP_SERVER_LISTENERS as usize).saturating_mul(2);
            guard.retain(|_, e| !(e.last_gen < cur_gen && e.old_closed));
            if guard.len() < max_pooled || guard.contains_key(&(key_host.clone(), bound_port)) {
                guard.insert(
                    (key_host, bound_port),
                    PooledListener {
                        tcp: saved,
                        last_gen: cur_gen,
                        old_closed: false,
                    },
                );
            }
        }
        Ok((listener, bound_port, cur_gen))
    }
}

impl Default for HttpListenerPool {
    fn default() -> Self {
        Self::new()
    }
}

struct OpenListener {
    tcp: TcpListener,
    _guard: OwnedHandleGuard,
}

pub(crate) enum AcceptStep {
    Accepted(Box<RealExchangeInner>),
    #[cfg(unix)]
    WouldBlock(RawFd),
    Err(HttpServerErr),
}

pub(crate) struct RealListenerInner {
    listener_id: u64,
    open: Mutex<Option<OpenListener>>,
    port: u16,
    tls: Option<Arc<ServerConfig>>,
    max_body_bytes: usize,
    idle_timeout_ms: u64,
    closed: Arc<AtomicBool>,
    drain: Option<Arc<AtomicBool>>,
    connections: Arc<HandleCounter>,
    #[cfg(unix)]
    reactors: Mutex<Vec<Weak<ReactorControl>>>,
    pool_lease: Option<(Arc<HttpListenerPool>, (String, u16), u64)>,
}

impl Drop for RealListenerInner {
    fn drop(&mut self) {
        self.close();
    }
}

impl RealListenerInner {
    #[expect(
        clippy::too_many_arguments,
        reason = "HTTP listener binding takes explicit address, TLS, limits, accounting, pool, and drain state"
    )]
    pub(crate) fn bind(
        host: &str,
        addr: SocketAddr,
        tls: Option<Arc<ServerConfig>>,
        max_body_bytes: usize,
        idle_timeout_ms: u64,
        listener_guard: OwnedHandleGuard,
        connections: Arc<HandleCounter>,
        listener_pool: Option<&Arc<HttpListenerPool>>,
        drain: Option<Arc<AtomicBool>>,
    ) -> Result<Self, HttpServerErr> {
        let port = addr.port();
        let key_host = addr.ip().to_string();
        let (listener, bound_port, pool_lease) = if let Some(pool) = listener_pool {
            let (listener, bound_port, bound_gen) = pool.get_or_bind(host, addr)?;
            (
                listener,
                bound_port,
                Some((Arc::clone(pool), (key_host, bound_port), bound_gen)),
            )
        } else {
            let listener = TcpListener::bind(addr).map_err(|e| match e.kind() {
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
            (listener, bound_port, None)
        };
        let listener_id = NEXT_LISTENER_ID.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            listener_id,
            open: Mutex::new(Some(OpenListener {
                tcp: listener,
                _guard: listener_guard,
            })),
            port: bound_port,
            tls,
            max_body_bytes,
            idle_timeout_ms,
            closed: Arc::new(AtomicBool::new(false)),
            drain,
            connections,
            #[cfg(unix)]
            reactors: Mutex::new(Vec::new()),
            pool_lease,
        })
    }

    pub(crate) fn listener_id(&self) -> u64 {
        self.listener_id
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    #[cfg(unix)]
    pub(crate) fn attach_reactor(&self, control: &Arc<ReactorControl>) -> bool {
        {
            let mut list = self.reactors.lock().unwrap_or_else(PoisonError::into_inner);
            list.retain(|w| w.strong_count() > 0);
            if !list.iter().any(|w| w.as_ptr() == Arc::as_ptr(control)) {
                list.push(Arc::downgrade(control));
            }
        }
        !self.closed.load(Ordering::SeqCst)
    }

    pub(crate) fn is_closed_or_draining(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
            || self
                .drain
                .as_ref()
                .is_some_and(|d| d.load(Ordering::Acquire))
    }

    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let dropped = self
            .open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        #[cfg(unix)]
        {
            let keepalive: Option<Arc<dyn std::any::Any + Send + Sync>> =
                dropped.map(|o| Arc::new(o) as Arc<dyn std::any::Any + Send + Sync>);
            let attached: Vec<Arc<ReactorControl>> = {
                let mut list = self.reactors.lock().unwrap_or_else(PoisonError::into_inner);
                let live: Vec<_> = list.iter().filter_map(Weak::upgrade).collect();
                list.clear();
                live
            };
            for control in attached {
                control.deregister_listener_sync(self.listener_id, keepalive.clone());
            }
            drop(keepalive);
        }
        #[cfg(not(unix))]
        drop(dropped);
        if let Some((pool, key, bound_gen)) = &self.pool_lease {
            pool.release_listener(key, *bound_gen);
        }
    }

    pub(crate) fn try_accept_nonblocking(&self, cancel: &AtomicBool) -> AcceptStep {
        if self.is_closed_or_draining() || cancel.load(Ordering::Acquire) {
            return AcceptStep::Err(HttpServerErr::ConnectionClosed);
        }
        loop {
            let (accepted, fd) = {
                let guard = self.open.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(open) = guard.as_ref() else {
                    return AcceptStep::Err(HttpServerErr::ConnectionClosed);
                };
                #[cfg(unix)]
                let fd = open.tcp.as_raw_fd();
                #[cfg(not(unix))]
                let fd = ();
                (open.tcp.accept(), fd)
            };
            match accepted {
                Ok((stream, peer)) => {
                    let Some(conn_guard) = OwnedHandleGuard::try_acquire(
                        &self.connections,
                        MO_LIMIT_HTTP_SERVER_CONNECTIONS,
                    ) else {
                        drop(stream);
                        return AcceptStep::Err(HttpServerErr::TooManyConnections);
                    };
                    if let Err(err) = stream.set_nonblocking(true) {
                        drop(stream);
                        return AcceptStep::Err(HttpServerErr::IoError(err.to_string()));
                    }
                    let _ = stream.set_nodelay(true);
                    let conn_stream = match &self.tls {
                        Some(cfg) => ConnStream::PendingTls {
                            stream,
                            cfg: Arc::clone(cfg),
                        },
                        None => ConnStream::Plain(stream),
                    };
                    return AcceptStep::Accepted(Box::new(RealExchangeInner::new(
                        conn_stream,
                        peer.to_string(),
                        self.max_body_bytes,
                        self.idle_timeout_ms,
                        conn_guard,
                        self.drain.clone(),
                    )));
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    #[cfg(unix)]
                    {
                        return AcceptStep::WouldBlock(fd);
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = fd;
                        return AcceptStep::Err(HttpServerErr::TimedOut);
                    }
                }
                Err(e) => return AcceptStep::Err(HttpServerErr::IoError(e.to_string())),
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct ParsedHead {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) query: Vec<(String, String)>,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) is_http_1_1: bool,
    pub(crate) keep_alive: bool,
    pub(crate) framing: BodyFraming,
    pub(crate) expect_continue: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum BodyFraming {
    Empty,
    ContentLength(usize),
    Chunked,
}

pub(crate) enum ChunkedState {
    SizeLine,
    Data { remaining: usize },
    DataCrLf,
    Trailers { count: u64, bytes: usize },
    Done,
}

pub(crate) enum BodyReadMode {
    Eof,
    Fixed { remaining: usize },
    Chunked { state: ChunkedState, chunks: usize },
    Buffered { data: Arc<Vec<u8>>, pos: usize },
}

pub(crate) enum ExchangePhase {
    Ready,
    ReadingBody {
        head: ParsedHead,
        head_delivered: bool,
        reader: BodyReadMode,
        streamed_bytes: usize,
    },
    AwaitingResponse {
        head: ParsedHead,
        head_delivered: bool,
        buffered_body: Arc<Vec<u8>>,
    },
    StreamingResponse {
        keep_alive: bool,
        suppress_body: bool,
    },
    Upgraded,
    Closed,
}

pub(crate) enum HeadParseStep {
    Parsed(ParsedHead),
    NeedMore,
    Reject(HttpServerErr),
}

pub(crate) enum BodyStep {
    Chunk(Vec<u8>),
    Eof,
    NeedMore,
    Err(HttpServerErr),
}

pub(crate) enum ExchangeWritePost {
    Response {
        keep_alive: bool,
    },
    StartStream {
        keep_alive: bool,
        suppress_body: bool,
    },
    StreamChunk,
    FinishStream {
        keep_alive: bool,
    },
    StartSse,
    SseBytes,
    UpgradeWs,
}

pub(crate) struct PreparedExchangeWrite {
    pub(crate) bytes: Vec<u8>,
    pub(crate) post: ExchangeWritePost,
}

pub(crate) enum ExchangeWriteComplete {
    Unit,
    WsUpgraded(RealWsInner),
}

pub(crate) struct PreparedWsWrite {
    pub(crate) bytes: Vec<u8>,
    pub(crate) close_after: bool,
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
    conn_guard: Option<OwnedHandleGuard>,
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
            conn_guard: Some(conn_guard),
        }
    }

    #[cfg(unix)]
    pub(crate) fn stream_fd(&self) -> Option<RawFd> {
        self.stream.as_ref().map(ConnStream::raw_fd)
    }

    pub(crate) fn max_body_bytes(&self) -> usize {
        self.max_body_bytes
    }

    pub(crate) fn requests_served(&self) -> u32 {
        self.requests_served
    }

    pub(crate) fn has_buffered_bytes(&self) -> bool {
        self.pos < self.buf.len()
    }

    pub(crate) fn needs_tls_handshake(&self) -> bool {
        self.stream
            .as_ref()
            .is_some_and(ConnStream::needs_tls_handshake)
    }

    pub(crate) fn is_draining(&self) -> bool {
        self.drain
            .as_ref()
            .is_some_and(|d| d.load(Ordering::Acquire))
    }

    pub(crate) fn drain_flag(&self) -> Option<Arc<AtomicBool>> {
        self.drain.clone()
    }

    pub(crate) fn tls_handshake_timeout(&self) -> Duration {
        Duration::from_millis(
            self.idle_timeout_ms
                .min(MO_LIMIT_HTTP_SERVER_TLS_HANDSHAKE_MS),
        )
    }

    pub(crate) fn header_timeout(&self) -> Duration {
        Duration::from_millis(
            self.idle_timeout_ms
                .min(MO_LIMIT_HTTP_SERVER_HEADER_TIMEOUT_MS),
        )
    }

    pub(crate) fn idle_timeout(&self) -> Duration {
        Duration::from_millis(self.idle_timeout_ms)
    }

    pub(crate) fn body_timeout(&self) -> Duration {
        Duration::from_millis(self.idle_timeout_ms)
    }

    pub(crate) fn write_timeout(&self) -> Duration {
        Duration::from_millis(
            self.idle_timeout_ms
                .min(MO_LIMIT_HTTP_SERVER_WRITE_TIMEOUT_MS),
        )
    }

    pub(crate) fn begin_read_request(&mut self) -> Result<Option<ParsedRequest>, HttpServerErr> {
        if let ExchangePhase::ReadingBody {
            head,
            head_delivered,
            ..
        }
        | ExchangePhase::AwaitingResponse {
            head,
            head_delivered,
            ..
        } = &mut self.phase
        {
            if !*head_delivered {
                *head_delivered = true;
                return Ok(Some(ParsedRequest {
                    method: head.method.clone(),
                    path: head.path.clone(),
                    query: head.query.clone(),
                    headers: head.headers.clone(),
                    body: Arc::new(Vec::new()),
                    peer: self.peer_addr.clone(),
                }));
            }
            return Err(HttpServerErr::ProtocolError(
                "request already read; finish streaming body before reading next".to_string(),
            ));
        }
        if !matches!(self.phase, ExchangePhase::Ready) {
            return Err(HttpServerErr::ConnectionClosed);
        }
        self.compact_buf();
        Ok(None)
    }

    pub(crate) fn begin_body_reader(&mut self) -> Result<bool, HttpServerErr> {
        match &self.phase {
            ExchangePhase::Ready => {
                self.compact_buf();
                Ok(false)
            }
            ExchangePhase::AwaitingResponse { .. } => {
                let old = std::mem::replace(&mut self.phase, ExchangePhase::Closed);
                if let ExchangePhase::AwaitingResponse {
                    head,
                    head_delivered,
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
                        head_delivered,
                        reader,
                        streamed_bytes: 0,
                    };
                }
                Ok(true)
            }
            ExchangePhase::ReadingBody { .. } => Ok(true),
            ExchangePhase::StreamingResponse { .. } | ExchangePhase::Upgraded => {
                Err(HttpServerErr::AlreadyResponded)
            }
            ExchangePhase::Closed => Err(HttpServerErr::ConnectionClosed),
        }
    }

    pub(crate) fn finish_read_request(&mut self, head: ParsedHead, body: Vec<u8>) -> ParsedRequest {
        let shared_body = Arc::new(body);
        let result = ParsedRequest {
            method: head.method.clone(),
            path: head.path.clone(),
            query: head.query.clone(),
            headers: head.headers.clone(),
            body: Arc::clone(&shared_body),
            peer: self.peer_addr.clone(),
        };
        self.phase = ExchangePhase::AwaitingResponse {
            head,
            head_delivered: true,
            buffered_body: shared_body,
        };
        result
    }

    pub(crate) fn enter_body_too_large(&mut self, mut head: ParsedHead, head_delivered: bool) {
        head.keep_alive = false;
        self.pos = 0;
        self.buf = Vec::new();
        self.phase = ExchangePhase::AwaitingResponse {
            head,
            head_delivered,
            buffered_body: Arc::new(Vec::new()),
        };
    }

    pub(crate) fn enter_reading_body(&mut self, head: ParsedHead) {
        let reader = body_mode_from_framing(head.framing);
        self.phase = ExchangePhase::ReadingBody {
            head,
            head_delivered: false,
            reader,
            streamed_bytes: 0,
        };
    }

    pub(crate) fn ensure_tls_conn(&mut self) -> Result<(), HttpServerErr> {
        if !matches!(self.stream, Some(ConnStream::PendingTls { .. })) {
            return Ok(());
        }
        let Some(ConnStream::PendingTls { stream, cfg }) = self.stream.take() else {
            return Ok(());
        };
        match ServerConnection::new(cfg) {
            Ok(mut conn) => {
                conn.set_buffer_limit(Some(TLS_RECORD_BUF_LIMIT));
                self.stream = Some(ConnStream::Tls {
                    stream,
                    conn: Box::new(conn),
                });
                Ok(())
            }
            Err(e) => {
                self.stream = Some(ConnStream::Plain(stream));
                Err(HttpServerErr::InvalidTls(e.to_string()))
            }
        }
    }

    #[cfg(unix)]
    pub(crate) fn step_tls_handshake(&mut self) -> IoStep<()> {
        if let Err(err) = self.ensure_tls_conn() {
            return IoStep::Err(err);
        }
        let Some(stream) = self.stream.as_mut() else {
            return IoStep::Closed;
        };
        stream.step_tls_handshake()
    }

    #[cfg(unix)]
    pub(crate) fn step_read_into_buf(&mut self) -> IoStep<usize> {
        let Some(stream) = self.stream.as_mut() else {
            return IoStep::Closed;
        };
        let mut tmp = [0u8; 8192];
        match stream.step_read(&mut tmp) {
            IoStep::Ready(0) => IoStep::Ready(0),
            IoStep::Ready(n) => {
                self.buf.extend_from_slice(&tmp[..n]);
                IoStep::Ready(n)
            }
            IoStep::Wait(interest) => IoStep::Wait(interest),
            IoStep::Yield => IoStep::Yield,
            IoStep::Closed => IoStep::Closed,
            IoStep::Err(err) => IoStep::Err(err),
        }
    }

    #[cfg(unix)]
    pub(crate) fn step_write_slice(&mut self, bytes: &[u8], written: &mut usize) -> IoStep<()> {
        let Some(stream) = self.stream.as_mut() else {
            return IoStep::Closed;
        };
        stream.step_write_slice(bytes, written)
    }

    pub(crate) fn compact_buf(&mut self) {
        if self.pos > 0 {
            if self.pos >= self.buf.len() {
                self.buf.clear();
            } else {
                self.buf.drain(..self.pos);
            }
            self.pos = 0;
        }
        if self.buf.is_empty() && self.buf.capacity() > BUF_SHRINK_THRESHOLD {
            self.buf.shrink_to(4096);
        }
    }

    pub(crate) fn try_parse_buffered_head(&mut self) -> HeadParseStep {
        if let Some(end) = find_crlf_crlf(&self.buf[self.pos..]) {
            if end > MO_LIMIT_HTTP_SERVER_HEADER_BYTES as usize {
                return HeadParseStep::Reject(HttpServerErr::ProtocolError(
                    "HTTP request headers exceed limit".to_string(),
                ));
            }
            let raw = self.buf[self.pos..self.pos + end].to_vec();
            self.pos += end + 4;
            return match decode_head(&raw, self.requests_served) {
                Ok(head) => HeadParseStep::Parsed(head),
                Err(err) => HeadParseStep::Reject(err),
            };
        }
        if self.buf.len().saturating_sub(self.pos) > MO_LIMIT_HTTP_SERVER_HEADER_BYTES as usize {
            return HeadParseStep::Reject(HttpServerErr::ProtocolError(
                "HTTP request headers exceed limit".to_string(),
            ));
        }
        HeadParseStep::NeedMore
    }

    pub(crate) fn try_read_body_step(
        &mut self,
        mode: &mut BodyReadMode,
        max_bytes: usize,
    ) -> BodyStep {
        match mode {
            BodyReadMode::Eof => BodyStep::Eof,
            BodyReadMode::Buffered { data, pos } => {
                if *pos >= data.len() {
                    *mode = BodyReadMode::Eof;
                    return BodyStep::Eof;
                }
                let take = (data.len() - *pos).min(max_bytes);
                let out = data[*pos..*pos + take].to_vec();
                *pos += take;
                BodyStep::Chunk(out)
            }
            BodyReadMode::Fixed { remaining } => {
                if *remaining == 0 {
                    *mode = BodyReadMode::Eof;
                    return BodyStep::Eof;
                }
                if self.pos == self.buf.len() {
                    self.compact_buf();
                    return BodyStep::NeedMore;
                }
                let avail = self.buf.len() - self.pos;
                let take = avail.min(*remaining).min(max_bytes);
                let out = self.buf[self.pos..self.pos + take].to_vec();
                self.pos += take;
                *remaining -= take;
                if *remaining == 0 {
                    *mode = BodyReadMode::Eof;
                }
                BodyStep::Chunk(out)
            }
            BodyReadMode::Chunked { state, chunks } => {
                let step = self.try_step_chunked(state, chunks, max_bytes);
                if matches!(state, ChunkedState::Done) {
                    *mode = BodyReadMode::Eof;
                }
                step
            }
        }
    }

    pub(crate) fn try_next_body_chunk_buffered(&mut self, max_bytes: usize) -> BodyStep {
        let limit = max_bytes.clamp(1, MO_LIMIT_HTTP_SERVER_BODY_BYTES as usize);
        let old = std::mem::replace(&mut self.phase, ExchangePhase::Closed);
        let ExchangePhase::ReadingBody {
            head,
            head_delivered,
            mut reader,
            mut streamed_bytes,
        } = old
        else {
            self.phase = old;
            return BodyStep::Err(HttpServerErr::ConnectionClosed);
        };
        let step = self.try_read_body_step(&mut reader, limit);
        match step {
            BodyStep::Chunk(bytes) => {
                streamed_bytes = streamed_bytes.saturating_add(bytes.len());
                if streamed_bytes > self.max_body_bytes {
                    self.enter_body_too_large(head, head_delivered);
                    return BodyStep::Err(HttpServerErr::BodyTooLarge(self.max_body_bytes as i64));
                }
                self.phase = ExchangePhase::ReadingBody {
                    head,
                    head_delivered,
                    reader,
                    streamed_bytes,
                };
                BodyStep::Chunk(bytes)
            }
            BodyStep::Eof => {
                self.phase = ExchangePhase::AwaitingResponse {
                    head,
                    head_delivered,
                    buffered_body: Arc::new(Vec::new()),
                };
                BodyStep::Eof
            }
            BodyStep::NeedMore => {
                self.phase = ExchangePhase::ReadingBody {
                    head,
                    head_delivered,
                    reader,
                    streamed_bytes,
                };
                BodyStep::NeedMore
            }
            BodyStep::Err(HttpServerErr::BodyTooLarge(limit)) => {
                self.enter_body_too_large(head, head_delivered);
                BodyStep::Err(HttpServerErr::BodyTooLarge(limit))
            }
            BodyStep::Err(err) => BodyStep::Err(err),
        }
    }

    fn try_read_line_crlf(&mut self) -> Result<Option<Vec<u8>>, HttpServerErr> {
        if let Some(rel) = find_crlf(&self.buf[self.pos..]) {
            if rel > MAX_CHUNK_LINE_BYTES {
                return Err(HttpServerErr::ProtocolError(
                    "chunk header line too long".to_string(),
                ));
            }
            let line = self.buf[self.pos..self.pos + rel].to_vec();
            self.pos += rel + 2;
            return Ok(Some(line));
        }
        if self.buf.len().saturating_sub(self.pos) > MAX_CHUNK_LINE_BYTES {
            return Err(HttpServerErr::ProtocolError(
                "chunk header line too long".to_string(),
            ));
        }
        self.compact_buf();
        Ok(None)
    }

    fn try_step_chunked(
        &mut self,
        state: &mut ChunkedState,
        chunks: &mut usize,
        max_bytes: usize,
    ) -> BodyStep {
        loop {
            match state {
                ChunkedState::Done => return BodyStep::Eof,
                ChunkedState::SizeLine => {
                    let line = match self.try_read_line_crlf() {
                        Ok(Some(line)) => line,
                        Ok(None) => return BodyStep::NeedMore,
                        Err(err) => return BodyStep::Err(err),
                    };
                    if line.contains(&b'\r') || line.contains(&b'\n') || line.contains(&0) {
                        return BodyStep::Err(HttpServerErr::ProtocolError(
                            "invalid chunk size line".to_string(),
                        ));
                    }
                    let Ok(line_str) = std::str::from_utf8(&line) else {
                        return BodyStep::Err(HttpServerErr::ProtocolError(
                            "non-UTF8 chunk size".into(),
                        ));
                    };
                    let hex_part = line_str
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim_end_matches([' ', '\t']);
                    if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return BodyStep::Err(HttpServerErr::ProtocolError(
                            "invalid chunk size".into(),
                        ));
                    }
                    let Ok(size) = usize::from_str_radix(hex_part, 16) else {
                        return BodyStep::Err(HttpServerErr::ProtocolError(
                            "invalid chunk size".into(),
                        ));
                    };
                    if size == 0 {
                        *state = ChunkedState::Trailers { count: 0, bytes: 0 };
                    } else {
                        if size > self.max_body_bytes {
                            return BodyStep::Err(HttpServerErr::BodyTooLarge(
                                self.max_body_bytes as i64,
                            ));
                        }
                        *chunks = chunks.saturating_add(1);
                        if *chunks > MAX_HTTP_SERVER_CHUNKS {
                            return BodyStep::Err(HttpServerErr::ProtocolError(
                                "too many HTTP chunks".to_string(),
                            ));
                        }
                        *state = ChunkedState::Data { remaining: size };
                    }
                }
                ChunkedState::Data { remaining } => {
                    if self.pos == self.buf.len() {
                        self.compact_buf();
                        return BodyStep::NeedMore;
                    }
                    let avail = self.buf.len() - self.pos;
                    let take = avail.min(*remaining).min(max_bytes);
                    let out = self.buf[self.pos..self.pos + take].to_vec();
                    self.pos += take;
                    *remaining -= take;
                    if *remaining == 0 {
                        *state = ChunkedState::DataCrLf;
                    }
                    return BodyStep::Chunk(out);
                }
                ChunkedState::DataCrLf => {
                    let line = match self.try_read_line_crlf() {
                        Ok(Some(line)) => line,
                        Ok(None) => return BodyStep::NeedMore,
                        Err(err) => return BodyStep::Err(err),
                    };
                    if !line.is_empty() {
                        return BodyStep::Err(HttpServerErr::ProtocolError(
                            "expected CRLF after chunk".to_string(),
                        ));
                    }
                    *state = ChunkedState::SizeLine;
                }
                ChunkedState::Trailers { count, bytes } => {
                    let line = match self.try_read_line_crlf() {
                        Ok(Some(line)) => line,
                        Ok(None) => return BodyStep::NeedMore,
                        Err(err) => return BodyStep::Err(err),
                    };
                    if line.is_empty() {
                        *state = ChunkedState::Done;
                        return BodyStep::Eof;
                    }
                    *count += 1;
                    *bytes = bytes.saturating_add(line.len() + 2);
                    if *count > MO_LIMIT_HTTP_SERVER_HEADERS
                        || *bytes > MO_LIMIT_HTTP_SERVER_HEADER_BYTES as usize
                    {
                        return BodyStep::Err(HttpServerErr::ProtocolError(
                            "chunked trailers exceed limit".to_string(),
                        ));
                    }
                    let Ok(line_str) = std::str::from_utf8(&line) else {
                        return BodyStep::Err(HttpServerErr::ProtocolError(
                            "non-UTF8 chunk trailer".to_string(),
                        ));
                    };
                    let Some((name, val)) = line_str.split_once(':') else {
                        return BodyStep::Err(HttpServerErr::ProtocolError(
                            "malformed chunk trailer".to_string(),
                        ));
                    };
                    if name.is_empty()
                        || !name.bytes().all(is_valid_tchar)
                        || !val.bytes().all(is_valid_header_value_byte)
                    {
                        return BodyStep::Err(HttpServerErr::ProtocolError(
                            "invalid chunk trailer".to_string(),
                        ));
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

    pub(crate) fn prepare_write_response(
        &mut self,
        status: i64,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<PreparedExchangeWrite, HttpServerErr> {
        let code = validate_status(status)?;
        validate_outgoing_headers(headers)?;
        let head = self.take_awaiting_head()?;
        let can_keep_alive = head.keep_alive
            && u64::from(self.requests_served + 1) < MO_LIMIT_HTTP_SERVER_KEEPALIVE_REQUESTS
            && !header_requests_close(headers);

        let no_body = code == 204 || code == 304 || head.method == "HEAD";
        let mut explicit_cl: Option<usize> = None;
        let mut wire = Vec::with_capacity(256 + if no_body { 0 } else { body.len() });
        wire.extend_from_slice(format!("HTTP/1.1 {code} {}\r\n", status_reason(code)).as_bytes());
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("content-length") {
                let trimmed = trim_ows(v);
                if trimmed.bytes().all(|b| b.is_ascii_digit())
                    && let Ok(n) = trimmed.parse::<usize>()
                {
                    explicit_cl = Some(n);
                }
                continue;
            }
            if k.eq_ignore_ascii_case("transfer-encoding") || k.eq_ignore_ascii_case("connection") {
                continue;
            }
            wire.extend_from_slice(k.as_bytes());
            wire.extend_from_slice(b": ");
            wire.extend_from_slice(v.as_bytes());
            wire.extend_from_slice(b"\r\n");
        }
        if code != 204 && code != 304 {
            let cl_val = if head.method == "HEAD" && body.is_empty() {
                explicit_cl.unwrap_or(0)
            } else {
                body.len()
            };
            wire.extend_from_slice(format!("Content-Length: {cl_val}\r\n").as_bytes());
        }
        wire.extend_from_slice(if can_keep_alive {
            b"Connection: keep-alive\r\n\r\n"
        } else {
            b"Connection: close\r\n\r\n"
        });
        if !no_body {
            wire.extend_from_slice(body);
        }
        Ok(PreparedExchangeWrite {
            bytes: wire,
            post: ExchangeWritePost::Response {
                keep_alive: can_keep_alive,
            },
        })
    }

    pub(crate) fn prepare_start_stream(
        &mut self,
        status: i64,
        headers: &[(String, String)],
    ) -> Result<PreparedExchangeWrite, HttpServerErr> {
        let code = validate_status(status)?;
        validate_outgoing_headers(headers)?;
        let head = self.take_awaiting_head()?;
        let can_keep_alive = head.keep_alive
            && u64::from(self.requests_served + 1) < MO_LIMIT_HTTP_SERVER_KEEPALIVE_REQUESTS
            && !header_requests_close(headers);
        let suppress_body = code == 204 || code == 304 || head.method == "HEAD";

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
        if !suppress_body {
            wire.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
        }
        wire.extend_from_slice(if can_keep_alive {
            b"Connection: keep-alive\r\n\r\n"
        } else {
            b"Connection: close\r\n\r\n"
        });
        Ok(PreparedExchangeWrite {
            bytes: wire,
            post: ExchangeWritePost::StartStream {
                keep_alive: can_keep_alive,
                suppress_body,
            },
        })
    }

    pub(crate) fn prepare_write_stream_chunk(
        &mut self,
        data: &[u8],
    ) -> Result<PreparedExchangeWrite, HttpServerErr> {
        let ExchangePhase::StreamingResponse { suppress_body, .. } = self.phase else {
            return Err(HttpServerErr::ConnectionClosed);
        };
        if suppress_body || data.is_empty() {
            return Ok(PreparedExchangeWrite {
                bytes: Vec::new(),
                post: ExchangeWritePost::StreamChunk,
            });
        }
        let mut wire = Vec::with_capacity(data.len() + 24);
        wire.extend_from_slice(format!("{:x}\r\n", data.len()).as_bytes());
        wire.extend_from_slice(data);
        wire.extend_from_slice(b"\r\n");
        Ok(PreparedExchangeWrite {
            bytes: wire,
            post: ExchangeWritePost::StreamChunk,
        })
    }

    pub(crate) fn prepare_finish_stream(&mut self) -> Result<PreparedExchangeWrite, HttpServerErr> {
        let ExchangePhase::StreamingResponse {
            keep_alive,
            suppress_body,
        } = self.phase
        else {
            return Err(HttpServerErr::ConnectionClosed);
        };
        let bytes = if suppress_body {
            Vec::new()
        } else {
            b"0\r\n\r\n".to_vec()
        };
        Ok(PreparedExchangeWrite {
            bytes,
            post: ExchangeWritePost::FinishStream { keep_alive },
        })
    }

    pub(crate) fn prepare_start_sse(
        &mut self,
        headers: &[(String, String)],
    ) -> Result<PreparedExchangeWrite, HttpServerErr> {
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
        Ok(PreparedExchangeWrite {
            bytes: wire,
            post: ExchangeWritePost::StartSse,
        })
    }

    pub(crate) fn prepare_write_sse_bytes(
        &mut self,
        bytes: Vec<u8>,
    ) -> Result<PreparedExchangeWrite, HttpServerErr> {
        if !matches!(self.phase, ExchangePhase::Upgraded) {
            return Err(HttpServerErr::ConnectionClosed);
        }
        Ok(PreparedExchangeWrite {
            bytes,
            post: ExchangeWritePost::SseBytes,
        })
    }

    pub(crate) fn prepare_upgrade_ws(&mut self) -> Result<PreparedExchangeWrite, HttpServerErr> {
        let head = self.take_awaiting_head()?;
        let valid_upgrade = head.is_http_1_1
            && matches!(head.framing, BodyFraming::Empty)
            && self.pos == self.buf.len();
        let accept = valid_upgrade
            .then(|| websocket::accept_key(&head.method, &head.headers))
            .flatten();
        let Some(accept) = accept else {
            let mut non_ka = head;
            non_ka.keep_alive = false;
            self.phase = ExchangePhase::AwaitingResponse {
                head: non_ka,
                head_delivered: true,
                buffered_body: Arc::new(Vec::new()),
            };
            return Err(HttpServerErr::ProtocolError(
                "invalid WebSocket upgrade request".to_string(),
            ));
        };
        let wire = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        Ok(PreparedExchangeWrite {
            bytes: wire.into_bytes(),
            post: ExchangeWritePost::UpgradeWs,
        })
    }

    pub(crate) fn complete_exchange_write(
        &mut self,
        post: ExchangeWritePost,
    ) -> Result<ExchangeWriteComplete, HttpServerErr> {
        match post {
            ExchangeWritePost::Response { keep_alive } => {
                self.requests_served += 1;
                if keep_alive {
                    self.phase = ExchangePhase::Ready;
                } else {
                    self.close_stream();
                }
                Ok(ExchangeWriteComplete::Unit)
            }
            ExchangeWritePost::StartStream {
                keep_alive,
                suppress_body,
            } => {
                self.phase = ExchangePhase::StreamingResponse {
                    keep_alive,
                    suppress_body,
                };
                Ok(ExchangeWriteComplete::Unit)
            }
            ExchangeWritePost::StreamChunk | ExchangeWritePost::SseBytes => {
                Ok(ExchangeWriteComplete::Unit)
            }
            ExchangeWritePost::FinishStream { keep_alive } => {
                self.requests_served += 1;
                if keep_alive {
                    self.phase = ExchangePhase::Ready;
                } else {
                    self.close_stream();
                }
                Ok(ExchangeWriteComplete::Unit)
            }
            ExchangeWritePost::StartSse => {
                self.phase = ExchangePhase::Upgraded;
                Ok(ExchangeWriteComplete::Unit)
            }
            ExchangeWritePost::UpgradeWs => {
                self.phase = ExchangePhase::Upgraded;
                self.compact_buf();
                let leftover = std::mem::take(&mut self.buf);
                let Some(stream) = self.stream.take() else {
                    return Err(HttpServerErr::ConnectionClosed);
                };
                let Some(conn_guard) = self.conn_guard.take() else {
                    return Err(HttpServerErr::ConnectionClosed);
                };
                Ok(ExchangeWriteComplete::WsUpgraded(RealWsInner {
                    stream: Some(stream),
                    buf: leftover,
                    pos: 0,
                    framer: WebSocketFramer::default(),
                    idle_timeout_ms: self.idle_timeout_ms,
                    closed: false,
                    conn_guard: Some(conn_guard),
                }))
            }
        }
    }

    pub(crate) fn close_stream(&mut self) {
        self.phase = ExchangePhase::Closed;
        self.pos = 0;
        self.buf = Vec::new();
        if let Some(mut s) = self.stream.take() {
            s.shutdown();
        }
        self.conn_guard = None;
    }
}

impl Drop for RealExchangeInner {
    fn drop(&mut self) {
        self.close_stream();
    }
}

pub(crate) fn body_mode_from_framing(framing: BodyFraming) -> BodyReadMode {
    match framing {
        BodyFraming::Empty => BodyReadMode::Eof,
        BodyFraming::ContentLength(n) => BodyReadMode::Fixed { remaining: n },
        BodyFraming::Chunked => BodyReadMode::Chunked {
            state: ChunkedState::SizeLine,
            chunks: 0,
        },
    }
}

pub(crate) struct RealWsInner {
    stream: Option<ConnStream>,
    buf: Vec<u8>,
    pos: usize,
    framer: WebSocketFramer,
    idle_timeout_ms: u64,
    closed: bool,
    conn_guard: Option<OwnedHandleGuard>,
}

impl RealWsInner {
    #[cfg(unix)]
    pub(crate) fn stream_fd(&self) -> Option<RawFd> {
        self.stream.as_ref().map(ConnStream::raw_fd)
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed || self.stream.is_none()
    }

    pub(crate) fn write_timeout(&self) -> Duration {
        Duration::from_millis(
            self.idle_timeout_ms
                .min(MO_LIMIT_HTTP_SERVER_WRITE_TIMEOUT_MS),
        )
    }

    pub(crate) fn step_framer(&mut self) -> Option<Step> {
        let (consumed, step) = self.framer.step_slice(&self.buf[self.pos..])?;
        self.pos += consumed;
        if self.pos >= self.buf.len() {
            self.buf.clear();
            self.pos = 0;
            if self.buf.capacity() > BUF_SHRINK_THRESHOLD {
                self.buf.shrink_to(4096);
            }
        } else if self.pos >= 4096 && self.pos * 2 >= self.buf.len() {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        Some(step)
    }

    #[cfg(unix)]
    pub(crate) fn step_read_into_buf(&mut self) -> IoStep<usize> {
        if self.pos > 0 {
            if self.pos >= self.buf.len() {
                self.buf.clear();
            } else {
                self.buf.drain(..self.pos);
            }
            self.pos = 0;
        }
        if self.buf.len() >= MAX_WS_BUF_BYTES {
            return IoStep::Err(HttpServerErr::BodyTooLarge(
                MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES as i64,
            ));
        }
        let max_read = (MAX_WS_BUF_BYTES - self.buf.len()).min(8192);
        let Some(stream) = self.stream.as_mut() else {
            self.closed = true;
            return IoStep::Closed;
        };
        let mut tmp = [0u8; 8192];
        match stream.step_read(&mut tmp[..max_read]) {
            IoStep::Ready(0) => IoStep::Ready(0),
            IoStep::Ready(n) => {
                self.buf.extend_from_slice(&tmp[..n]);
                IoStep::Ready(n)
            }
            IoStep::Wait(interest) => IoStep::Wait(interest),
            IoStep::Yield => IoStep::Yield,
            IoStep::Closed => IoStep::Closed,
            IoStep::Err(err) => IoStep::Err(err),
        }
    }

    #[cfg(unix)]
    pub(crate) fn step_write_slice(&mut self, bytes: &[u8], written: &mut usize) -> IoStep<()> {
        let Some(stream) = self.stream.as_mut() else {
            self.closed = true;
            return IoStep::Closed;
        };
        stream.step_write_slice(bytes, written)
    }

    pub(crate) fn prepare_send_text(&self, text: &str) -> Result<PreparedWsWrite, HttpServerErr> {
        if self.is_closed() {
            return Err(HttpServerErr::ConnectionClosed);
        }
        if text.len() as u64 > MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES {
            return Err(HttpServerErr::BodyTooLarge(
                MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES as i64,
            ));
        }
        Ok(PreparedWsWrite {
            bytes: websocket::frame(TEXT, text.as_bytes()),
            close_after: false,
        })
    }

    pub(crate) fn prepare_send_bytes(
        &self,
        bytes: &[u8],
    ) -> Result<PreparedWsWrite, HttpServerErr> {
        if self.is_closed() {
            return Err(HttpServerErr::ConnectionClosed);
        }
        if bytes.len() as u64 > MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES {
            return Err(HttpServerErr::BodyTooLarge(
                MO_LIMIT_HTTP_SERVER_WS_MESSAGE_BYTES as i64,
            ));
        }
        Ok(PreparedWsWrite {
            bytes: websocket::frame(BINARY, bytes),
            close_after: false,
        })
    }

    pub(crate) fn prepare_send_ping(&self, bytes: &[u8]) -> Result<PreparedWsWrite, HttpServerErr> {
        if self.is_closed() {
            return Err(HttpServerErr::ConnectionClosed);
        }
        if bytes.len() > 125 {
            return Err(HttpServerErr::ProtocolError(
                "websocket ping payload exceeds 125 bytes".to_string(),
            ));
        }
        Ok(PreparedWsWrite {
            bytes: websocket::frame(PING, bytes),
            close_after: false,
        })
    }

    pub(crate) fn prepare_send_close(
        &self,
        code: i64,
        reason: &str,
    ) -> Result<Option<PreparedWsWrite>, HttpServerErr> {
        if self.is_closed() {
            return Ok(None);
        }
        let c = u16::try_from(code).unwrap_or(1000);
        Ok(Some(PreparedWsWrite {
            bytes: websocket::close_frame_with_reason(c, reason),
            close_after: true,
        }))
    }

    pub(crate) fn close_transport(&mut self) {
        self.closed = true;
        self.pos = 0;
        self.buf = Vec::new();
        self.framer = WebSocketFramer::default();
        if let Some(mut s) = self.stream.take() {
            s.shutdown();
        }
        self.conn_guard = None;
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
            && v.split(',')
                .any(|t| trim_ows(t).eq_ignore_ascii_case("close"))
    })
}

fn decode_head(raw: &[u8], requests_served: u32) -> Result<ParsedHead, HttpServerErr> {
    if raw.contains(&0) {
        return Err(HttpServerErr::ProtocolError(
            "NUL byte in HTTP request head".to_string(),
        ));
    }
    let text = std::str::from_utf8(raw)
        .map_err(|_| HttpServerErr::ProtocolError("non-UTF8 HTTP request head".to_string()))?;
    let mut lines = text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| HttpServerErr::ProtocolError("empty HTTP request".to_string()))?;
    if request_line.contains('\r') || request_line.contains('\n') {
        return Err(HttpServerErr::ProtocolError(
            "bare CR/LF in HTTP request line".to_string(),
        ));
    }
    let mut parts = request_line.split(' ');
    let method = parts
        .next()
        .filter(|m| !m.is_empty() && m.bytes().all(is_valid_tchar))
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
    let mut te_codings: Vec<String> = Vec::new();
    let mut host_count = 0usize;
    let mut conn_close = false;
    let mut conn_keep_alive = false;
    let mut expect_continue = false;

    for line in lines {
        if line.contains('\r') || line.contains('\n') {
            return Err(HttpServerErr::ProtocolError(
                "bare CR/LF in HTTP header".to_string(),
            ));
        }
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
        if raw_name.is_empty() || !raw_name.bytes().all(is_valid_tchar) {
            return Err(HttpServerErr::ProtocolError(
                "invalid HTTP header name".to_string(),
            ));
        }
        if !raw_val.bytes().all(is_valid_header_value_byte) {
            return Err(HttpServerErr::ProtocolError(
                "invalid HTTP header value".to_string(),
            ));
        }
        let name = raw_name.to_ascii_lowercase();
        let val = trim_ows(raw_val).to_owned();
        if name == "host" {
            host_count += 1;
            if val
                .bytes()
                .any(|b| b == b' ' || b == b'\t' || b == b'/' || b == b'@')
            {
                return Err(HttpServerErr::ProtocolError(
                    "invalid Host header".to_string(),
                ));
            }
        } else if name == "content-length" {
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                return Err(HttpServerErr::ProtocolError(
                    "invalid Content-Length header".to_string(),
                ));
            }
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
            let mut any_tok = false;
            for tok in val.split(',') {
                let t = trim_ows(tok);
                if t.is_empty() {
                    return Err(HttpServerErr::ProtocolError(
                        "invalid Transfer-Encoding header".to_string(),
                    ));
                }
                any_tok = true;
                te_codings.push(t.to_ascii_lowercase());
            }
            if !any_tok {
                return Err(HttpServerErr::ProtocolError(
                    "empty Transfer-Encoding header".to_string(),
                ));
            }
        } else if name == "connection" {
            for tok in val.split(',') {
                let t = trim_ows(tok);
                if t.eq_ignore_ascii_case("close") {
                    conn_close = true;
                } else if t.eq_ignore_ascii_case("keep-alive") {
                    conn_keep_alive = true;
                }
            }
        } else if name == "expect" {
            if val.eq_ignore_ascii_case("100-continue") {
                expect_continue = true;
            } else if is_http_1_1 {
                return Err(HttpServerErr::ProtocolError(
                    "unsupported Expect header".to_string(),
                ));
            }
        }
        headers.push((name, val));
    }

    if is_http_1_1 && host_count != 1 {
        return Err(HttpServerErr::ProtocolError(
            "HTTP/1.1 requires exactly one Host header".to_string(),
        ));
    }
    if !is_http_1_1 && host_count > 1 {
        return Err(HttpServerErr::ProtocolError(
            "duplicate Host header".to_string(),
        ));
    }
    if !te_codings.is_empty() {
        if !is_http_1_1 {
            return Err(HttpServerErr::ProtocolError(
                "Transfer-Encoding not allowed in HTTP/1.0".to_string(),
            ));
        }
        if content_length.is_some() {
            return Err(HttpServerErr::ProtocolError(
                "both Transfer-Encoding and Content-Length present".to_string(),
            ));
        }
        if te_codings.len() != 1 || te_codings[0] != "chunked" {
            return Err(HttpServerErr::ProtocolError(
                "unsupported Transfer-Encoding".to_string(),
            ));
        }
    }

    let framing = if !te_codings.is_empty() {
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
        is_http_1_1,
        keep_alive,
        framing,
        expect_continue,
    })
}

pub fn fuzz_parse_http_request(bytes: &[u8]) {
    for slice in [bytes, bytes.get(1..).unwrap_or(&[])] {
        let _ = decode_head(slice, 0);
        let mut ex = RealExchangeInner {
            stream: None,
            buf: slice.to_vec(),
            pos: 0,
            peer_addr: "127.0.0.1:0".to_string(),
            max_body_bytes: 65_536,
            idle_timeout_ms: 50,
            requests_served: 0,
            phase: ExchangePhase::Ready,
            drain: None,
            conn_guard: None,
        };
        if let HeadParseStep::Parsed(head) = ex.try_parse_buffered_head() {
            let mut mode = body_mode_from_framing(head.framing);
            let mut total = 0usize;
            while let BodyStep::Chunk(chunk) = ex.try_read_body_step(&mut mode, 65_536) {
                total = total.saturating_add(chunk.len());
                if total > ex.max_body_bytes {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod wire_hardening_tests {
    use super::*;

    #[test]
    fn chunk_size_rejects_leading_ows_and_accepts_trailing_bws_before_ext() {
        for raw in [
            b" 5\r\nhello\r\n0\r\n\r\n".as_slice(),
            b"\t5\r\nhello\r\n0\r\n\r\n",
        ] {
            let mut ex = RealExchangeInner {
                stream: None,
                buf: raw.to_vec(),
                pos: 0,
                peer_addr: "127.0.0.1:0".to_string(),
                max_body_bytes: 1024,
                idle_timeout_ms: 500,
                requests_served: 0,
                phase: ExchangePhase::Ready,
                drain: None,
                conn_guard: None,
            };
            let mut state = ChunkedState::SizeLine;
            let mut chunks = 0;
            let step = ex.try_step_chunked(&mut state, &mut chunks, 1024);
            assert!(
                matches!(step, BodyStep::Err(HttpServerErr::ProtocolError(_))),
                "expected protocol error for leading OWS"
            );
        }

        let mut ok_ex = RealExchangeInner {
            stream: None,
            buf: b"5 \t;ext=1\r\nhello\r\n0\r\n\r\n".to_vec(),
            pos: 0,
            peer_addr: "127.0.0.1:0".to_string(),
            max_body_bytes: 1024,
            idle_timeout_ms: 500,
            requests_served: 0,
            phase: ExchangePhase::Ready,
            drain: None,
            conn_guard: None,
        };
        let mut state = ChunkedState::SizeLine;
        let mut chunks = 0;
        let step = ok_ex.try_step_chunked(&mut state, &mut chunks, 1024);
        assert!(matches!(step, BodyStep::Chunk(ref chunk) if chunk.as_slice() == b"hello"));
    }

    #[test]
    fn listener_pool_evicts_retired_port_after_port_change_and_close() {
        let pool = Arc::new(HttpListenerPool::new());
        let listeners = Arc::new(HandleCounter::new(0));
        let connections = Arc::new(HandleCounter::new(0));
        let g1 = OwnedHandleGuard::try_acquire(&listeners, 8).expect("guard 1");
        let l1 = RealListenerInner::bind(
            "127.0.0.1",
            SocketAddr::from(([127, 0, 0, 1], 0)),
            None,
            1024,
            1000,
            g1,
            Arc::clone(&connections),
            Some(&pool),
            None,
        )
        .expect("bind port A");
        let port_a = l1.port();

        let probe = TcpListener::bind(("127.0.0.1", 0)).expect("probe free port");
        let port_b = probe.local_addr().expect("probe addr").port();
        drop(probe);
        assert_ne!(port_b, port_a);

        let _gen1 = pool.begin_generation();
        let g2 = OwnedHandleGuard::try_acquire(&listeners, 8).expect("guard 2");
        let l2 = RealListenerInner::bind(
            "127.0.0.1",
            SocketAddr::from(([127, 0, 0, 1], port_b)),
            None,
            1024,
            1000,
            g2,
            Arc::clone(&connections),
            Some(&pool),
            None,
        )
        .expect("bind port B");
        assert_eq!(l2.port(), port_b);

        l1.close();
        drop(l1);

        assert!(
            !pool
                .listeners
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_key(&("127.0.0.1".to_string(), port_a)),
            "HttpListenerPool must evict retired port {port_a} immediately"
        );
        let mut rebound = TcpListener::bind(("127.0.0.1", port_a));
        for _ in 0..20 {
            if rebound.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            rebound = TcpListener::bind(("127.0.0.1", port_a));
        }
        assert!(
            rebound.is_ok(),
            "retired port {port_a} should be released after gen-0 listener closes: {rebound:?}"
        );
        drop(rebound);
        l2.close();
        pool.clear();
    }

    #[test]
    fn listener_pool_same_gen_rebind_stays_bounded_and_releases_fd_on_close() {
        let pool = Arc::new(HttpListenerPool::new());
        let listeners = Arc::new(HandleCounter::new(0));
        let connections = Arc::new(HandleCounter::new(0));

        let g0 = OwnedHandleGuard::try_acquire(&listeners, 8).expect("guard 0");
        let l0 = RealListenerInner::bind(
            "127.0.0.1",
            SocketAddr::from(([127, 0, 0, 1], 0)),
            None,
            1024,
            1000,
            g0,
            Arc::clone(&connections),
            Some(&pool),
            None,
        )
        .expect("initial bind");
        let port = l0.port();
        l0.close();
        drop(l0);

        for _ in 0..6 {
            let g = OwnedHandleGuard::try_acquire(&listeners, 8).expect("guard");
            let l = RealListenerInner::bind(
                "127.0.0.1",
                SocketAddr::from(([127, 0, 0, 1], port)),
                None,
                1024,
                1000,
                g,
                Arc::clone(&connections),
                Some(&pool),
                None,
            )
            .expect("rebind same port in same generation");
            l.close();
            drop(l);
            let count = pool
                .listeners
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len();
            assert!(
                count <= 1,
                "same-gen bind/close must not accumulate pooled entries (got {count})"
            );
        }
        assert_eq!(listeners.get(), 0);
        let rebound = TcpListener::bind(("127.0.0.1", port));
        assert!(
            rebound.is_ok(),
            "closing same-gen listener must release the underlying TCP socket: {rebound:?}"
        );
        pool.clear();
    }

    #[test]
    fn chunked_rejects_oversized_chunk_and_chunk_flood_and_close_releases_guard() {
        let conns = Arc::new(HandleCounter::new(0));
        let guard = OwnedHandleGuard::try_acquire(&conns, 4).expect("conn guard");
        assert_eq!(conns.get(), 1);

        let mut oversize = RealExchangeInner {
            stream: None,
            buf: b"401\r\n".to_vec(),
            pos: 0,
            peer_addr: "127.0.0.1:0".to_string(),
            max_body_bytes: 1024,
            idle_timeout_ms: 500,
            requests_served: 0,
            phase: ExchangePhase::Ready,
            drain: None,
            conn_guard: Some(guard),
        };
        let mut state = ChunkedState::SizeLine;
        let mut chunks = 0usize;
        let step = oversize.try_step_chunked(&mut state, &mut chunks, 1024);
        assert!(matches!(
            step,
            BodyStep::Err(HttpServerErr::BodyTooLarge(1024))
        ));

        oversize.close_stream();
        assert_eq!(conns.get(), 0);
        assert_eq!(oversize.buf.capacity(), 0);

        let mut flood_wire = Vec::new();
        for _ in 0..=MAX_HTTP_SERVER_CHUNKS {
            flood_wire.extend_from_slice(b"1\r\na\r\n");
        }
        flood_wire.extend_from_slice(b"0\r\n\r\n");
        let mut flood_ex = RealExchangeInner {
            stream: None,
            buf: flood_wire,
            pos: 0,
            peer_addr: "127.0.0.1:0".to_string(),
            max_body_bytes: 1024 * 1024,
            idle_timeout_ms: 500,
            requests_served: 0,
            phase: ExchangePhase::Ready,
            drain: None,
            conn_guard: None,
        };
        let mut flood_state = ChunkedState::SizeLine;
        let mut flood_chunks = 0usize;
        let mut hit_protocol_err = false;
        for _ in 0..=(MAX_HTTP_SERVER_CHUNKS + 2) {
            match flood_ex.try_step_chunked(&mut flood_state, &mut flood_chunks, 1024) {
                BodyStep::Chunk(_) => {}
                BodyStep::Err(HttpServerErr::ProtocolError(_)) => {
                    hit_protocol_err = true;
                    break;
                }
                _ => break,
            }
        }
        assert!(
            hit_protocol_err,
            "expected chunk count flood to fail with ProtocolError"
        );
    }
}
