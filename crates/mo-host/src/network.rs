use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use mo_bytecode::Capability;
use mo_bytecode::types::TypeTable;
use mo_def::HostOpId;
use mo_def::limits::{
    MO_LIMIT_FAKE_QUOTE, MO_LIMIT_HOST_NAME, MO_LIMIT_LOOKUP_ADDRESSES, MO_LIMIT_LOOKUPS,
    MO_LIMIT_OPEN_CONNECTIONS, MO_LIMIT_RECEIVE_BYTES, MO_LIMIT_RECORDED_CALLS,
};
use mo_heap::{Heap, ScratchGuard, Value};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{AlertDescription, CertificateError, ClientConfig, ClientConnection, RootCertStore};

use crate::HostError;
use crate::files_common::find_case_tag;
#[cfg(unix)]
use crate::reactor::{OpReg, ReactorControl, ReactorOp, SocketReactor, StepStatus};
use crate::websocket::{self, ClientFrames};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TargetRule {
    host: String,
    port: u16,
}

#[derive(Clone)]
pub(crate) struct RecordedCallEntry {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[derive(Clone)]
enum ScriptedNetErr {
    UnknownHost(String),
    Refused(String, i64),
    TimedOut,
    Closed,
    Broken(String),
    Certificate(String),
}

#[derive(Clone)]
enum ScriptedReply {
    Respond(Vec<u8>),
    Fail(ScriptedNetErr),
    TruncateAfter(i64),
}

struct ScriptEntry {
    method: String,
    url_prefix: String,
    replies: Vec<ScriptedReply>,
    cursor: usize,
}

pub(crate) struct FakeScriptedState {
    scripts: Vec<ScriptEntry>,
    recorded: Vec<RecordedCallEntry>,
}

type FakePeerReplies = Vec<(Vec<u8>, Vec<u8>)>;
type FakePeersMap = std::collections::HashMap<String, Rc<FakePeerReplies>>;

pub(crate) enum SharedFakeNetwork {
    Peers {
        peers: Rc<FakePeersMap>,
        recorded: Rc<RefCell<Vec<RecordedCallEntry>>>,
        allowed: Option<Vec<TargetRule>>,
    },
    Scripted {
        state: Rc<RefCell<FakeScriptedState>>,
        allowed: Option<Vec<TargetRule>>,
    },
}

const OUTBOUND_TLS_BUF_LIMIT: usize = 64 * 1024;
#[cfg(unix)]
const NET_RECV_STEP_MAX_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(crate) struct ConnectionPoolRegistry {
    pools: Mutex<Vec<Weak<Mutex<ConnectionPool>>>>,
}

impl ConnectionPoolRegistry {
    fn new_pool(&self) -> Arc<Mutex<ConnectionPool>> {
        let pool = Arc::new(Mutex::new(ConnectionPool::default()));
        let mut pools = self
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pools.retain(|w| w.strong_count() > 0);
        pools.push(Arc::downgrade(&pool));
        pool
    }

    fn evict_one_for_pressure(&self, preferred: &Arc<Mutex<ConnectionPool>>) -> bool {
        if preferred
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .evict_expired()
        {
            return true;
        }
        let live: Vec<Arc<Mutex<ConnectionPool>>> = {
            let mut pools = self
                .pools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut live = Vec::with_capacity(pools.len());
            pools.retain(|w| match w.upgrade() {
                Some(arc) => {
                    live.push(arc);
                    true
                }
                None => false,
            });
            live
        };
        let mut evicted_any = false;
        for pool in &live {
            if !Arc::ptr_eq(pool, preferred)
                && pool
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .evict_expired()
            {
                evicted_any = true;
            }
        }
        if evicted_any {
            return true;
        }
        if preferred
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .idle
            .pop_front()
            .is_some()
        {
            return true;
        }
        let mut oldest_idx = None;
        let mut oldest_time = None;
        for (idx, pool) in live.iter().enumerate() {
            if Arc::ptr_eq(pool, preferred) {
                continue;
            }
            if let Some((_, ts, _)) = pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .idle
                .front()
                && oldest_time.is_none_or(|best| *ts < best)
            {
                oldest_time = Some(*ts);
                oldest_idx = Some(idx);
            }
        }
        if let Some(idx) = oldest_idx {
            return live[idx]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .idle
                .pop_front()
                .is_some();
        }
        false
    }
}

enum NetworkCap {
    Real {
        allowed: Option<Vec<TargetRule>>,
        pool: Arc<Mutex<ConnectionPool>>,
        registry: Arc<ConnectionPoolRegistry>,
    },
    Fake {
        peers: Rc<FakePeersMap>,
        recorded: Rc<RefCell<Vec<RecordedCallEntry>>>,
        allowed: Option<Vec<TargetRule>>,
    },
    FakeScripted {
        state: Rc<RefCell<FakeScriptedState>>,
        allowed: Option<Vec<TargetRule>>,
    },
}

struct RealTls {
    stream: TcpStream,
    conn: ClientConnection,
}

impl Drop for RealTls {
    fn drop(&mut self) {
        self.conn.send_close_notify();
        let _ = self.conn.write_tls(&mut self.stream);
    }
}

enum RealTransport {
    Plain(TcpStream),
    #[cfg(target_os = "linux")]
    Unix(std::os::unix::net::UnixStream),
    Tls(Box<RealTls>),
}

struct SocketLease {
    transport: RealTransport,
    open_connections: std::sync::Arc<crate::HandleCounter>,
}

impl Drop for SocketLease {
    fn drop(&mut self) {
        self.open_connections.release();
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Peer {
    host: String,
    port: u16,
    secure: bool,
}

#[derive(Default)]
struct ConnectionPool {
    idle: VecDeque<(Peer, Instant, SocketLease)>,
}

impl ConnectionPool {
    fn has_reusable(&mut self, peer: &Peer) -> bool {
        while let Some(index) = self
            .idle
            .iter()
            .rposition(|(candidate, _, _)| candidate == peer)
        {
            let Some((p, reused_at, mut socket)) = self.idle.remove(index) else {
                return false;
            };
            if reused_at.elapsed().as_secs() < mo_def::limits::MO_LIMIT_POOLED_CONNECTION_SECONDS
                && available_for_reuse(&mut socket.transport)
            {
                self.idle.push_back((p, reused_at, socket));
                return true;
            }
        }
        false
    }

    fn take(&mut self, peer: &Peer) -> Option<SocketLease> {
        while let Some(index) = self
            .idle
            .iter()
            .rposition(|(candidate, _, _)| candidate == peer)
        {
            let (_, reused_at, mut socket) = self.idle.remove(index)?;
            if reused_at.elapsed().as_secs() < mo_def::limits::MO_LIMIT_POOLED_CONNECTION_SECONDS
                && available_for_reuse(&mut socket.transport)
            {
                return Some(socket);
            }
        }
        None
    }
    fn evict_expired(&mut self) -> bool {
        let before = self.idle.len();
        self.idle.retain(|(_, reused_at, _)| {
            reused_at.elapsed().as_secs() < mo_def::limits::MO_LIMIT_POOLED_CONNECTION_SECONDS
        });
        self.idle.len() < before
    }
}

struct RealConnection {
    socket: Option<SocketLease>,
    started: Instant,
    idle_timeout: Duration,
    total_deadline: Option<Instant>,
    return_to: Option<(Arc<Mutex<ConnectionPool>>, Peer)>,
    websocket: ClientFrames,
}

impl RealConnection {
    fn op_deadline(&self) -> Instant {
        let idle_deadline = saturating_deadline(self.idle_timeout);
        self.total_deadline
            .map_or(idle_deadline, |total| total.min(idle_deadline))
    }

    fn recycle(&mut self) {
        if let Some(mut socket) = self.socket.take()
            && let Some((pool, key)) = &self.return_to
            && available_for_reuse(&mut socket.transport)
        {
            pool.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .idle
                .push_back((key.clone(), Instant::now(), socket));
        }
    }
}

#[cfg(unix)]
fn available_for_reuse(transport: &mut RealTransport) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let stream = match transport {
        RealTransport::Plain(stream) => stream,
        #[cfg(target_os = "linux")]
        RealTransport::Unix(_) => return false,
        RealTransport::Tls(tls) => {
            if !matches!(tls.conn.reader().into_first_chunk(), Err(error) if error.kind() == ErrorKind::WouldBlock)
            {
                return false;
            }
            &mut tls.stream
        }
    };
    let mut descriptors = [PollFd::new(stream, PollFlags::IN | PollFlags::HUP)];
    let now = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    matches!(poll(&mut descriptors, Some(&now)), Ok(0))
}

#[cfg(not(unix))]
fn available_for_reuse(_transport: &mut RealTransport) -> bool {
    false
}

struct FakeConnection {
    replies: Rc<FakePeerReplies>,
    recorded: Rc<RefCell<Vec<RecordedCallEntry>>>,
    secure: bool,
    host: String,
    port: u16,
    recorded_yet: bool,
    sent: Vec<u8>,
    position: i64,
    websocket: ClientFrames,
}

enum ActiveScriptedReply {
    Pending,
    Refused,
    Failed(ScriptedNetErr),
    Closed,
    Bytes {
        wire: Vec<u8>,
        pos: usize,
        fill_left: u64,
    },
}

struct ScriptedConnection {
    state: Rc<RefCell<FakeScriptedState>>,
    secure: bool,
    host: String,
    port: u16,
    sent: Vec<u8>,
    active: ActiveScriptedReply,
    websocket: ClientFrames,
}

enum ConnectionCap {
    Real(RefCell<RealConnection>),
    Fake(RefCell<FakeConnection>),
    Scripted(RefCell<ScriptedConnection>),
}

#[derive(Debug)]
enum NetErr {
    TimedOut,
    Closed,
    Refused,
    UnknownHost,
    Broken(String),
    Certificate(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundError {
    TimedOut,
    Closed,
    Refused,
    UnknownHost,
    Certificate(String),
    Broken(String),
}

impl From<NetErr> for OutboundError {
    fn from(err: NetErr) -> Self {
        match err {
            NetErr::TimedOut => Self::TimedOut,
            NetErr::Closed => Self::Closed,
            NetErr::Refused => Self::Refused,
            NetErr::UnknownHost => Self::UnknownHost,
            NetErr::Certificate(msg) => Self::Certificate(msg),
            NetErr::Broken(msg) => Self::Broken(msg),
        }
    }
}

pub struct OutboundStream {
    transport: RealTransport,
    idle_timeout: Duration,
    total_deadline: Instant,
}

fn saturating_deadline(timeout: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(timeout)
        .unwrap_or_else(|| now + Duration::from_secs(365 * 24 * 3600 * 100))
}

impl OutboundStream {
    pub fn connect(
        host: &str,
        port: u16,
        secure: bool,
        connect_timeout: Duration,
        idle_timeout: Duration,
        total_timeout: Duration,
    ) -> Result<Self, OutboundError> {
        if port == 0 || !host_named(host.as_bytes()) {
            return Err(OutboundError::UnknownHost);
        }
        if connect_timeout.is_zero() || total_timeout.is_zero() {
            return Err(OutboundError::TimedOut);
        }
        let total_deadline = saturating_deadline(total_timeout);
        let connect_deadline = saturating_deadline(connect_timeout).min(total_deadline);
        let addrs = resolve_host_with_deadline(host, port, connect_deadline, None)?;
        let stream = open_tcp_socket(&addrs, connect_deadline)?;
        let transport = if secure {
            RealTransport::Tls(Box::new(tls_handshake(
                stream,
                host,
                connect_deadline,
                None,
            )?))
        } else {
            RealTransport::Plain(stream)
        };
        Ok(Self {
            transport,
            idle_timeout,
            total_deadline,
        })
    }

    fn op_deadline(&self) -> Instant {
        saturating_deadline(self.idle_timeout).min(self.total_deadline)
    }

    pub fn send_all(&mut self, bytes: &[u8], stopping: &AtomicBool) -> Result<(), OutboundError> {
        let deadline = self.op_deadline();
        transport_send_all(&mut self.transport, bytes, deadline, Some(stopping))
            .map_err(OutboundError::from)
    }

    pub fn recv_some(
        &mut self,
        buf: &mut [u8],
        stopping: &AtomicBool,
    ) -> Result<usize, OutboundError> {
        let deadline = self.op_deadline();
        transport_receive_some(&mut self.transport, buf, deadline, Some(stopping))
            .map_err(OutboundError::from)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LookupState {
    Free,
    Running,
    Done,
    Abandoned,
}

enum LookupOutcome {
    Addresses(Vec<SocketAddr>),
    UnknownHost,
    Broken(String),
}

struct LookupSlot {
    state: LookupState,
    outcome: Option<LookupOutcome>,
}

struct LookupPool {
    slots: Vec<Arc<(Mutex<LookupSlot>, Condvar)>>,
}

static LOOKUP_POOL: std::sync::LazyLock<Mutex<LookupPool>> = std::sync::LazyLock::new(|| {
    let mut slots = Vec::with_capacity(MO_LIMIT_LOOKUPS as usize);
    for _ in 0..MO_LIMIT_LOOKUPS {
        slots.push(Arc::new((
            Mutex::new(LookupSlot {
                state: LookupState::Free,
                outcome: None,
            }),
            Condvar::new(),
        )));
    }
    Mutex::new(LookupPool { slots })
});

fn classify_dns_error(err: &io::Error) -> LookupOutcome {
    if err.raw_os_error().is_some() {
        return LookupOutcome::Broken(err.to_string());
    }
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("name or service not known")
        || lower.contains("no address associated")
        || lower.contains("nodename nor servname")
        || lower.contains("no such host")
        || lower.contains("unknown host")
    {
        LookupOutcome::UnknownHost
    } else {
        LookupOutcome::Broken(msg)
    }
}

fn resolve_host_with_deadline(
    host: &str,
    port: u16,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<SocketAddr>, NetErr> {
    if let Ok(address) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![SocketAddr::new(address, port)]);
    }
    let claimed = {
        let pool = LOOKUP_POOL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut chosen = None;
        for slot_arc in &pool.slots {
            let mut slot = slot_arc
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.state == LookupState::Free {
                slot.state = LookupState::Running;
                slot.outcome = None;
                chosen = Some(Arc::clone(slot_arc));
                break;
            }
        }
        chosen
    };

    let Some(slot_arc) = claimed else {
        return Err(NetErr::Broken("too many lookups still running".to_string()));
    };

    let host_owned = host.to_string();
    let worker_slot = Arc::clone(&slot_arc);
    let spawn_res = std::thread::Builder::new()
        .name("mo-dns".to_string())
        .spawn(move || {
            let outcome = match (host_owned.as_str(), port).to_socket_addrs() {
                Ok(iter) => {
                    let addrs: Vec<SocketAddr> =
                        iter.take(MO_LIMIT_LOOKUP_ADDRESSES as usize).collect();
                    if addrs.is_empty() {
                        LookupOutcome::UnknownHost
                    } else {
                        LookupOutcome::Addresses(addrs)
                    }
                }
                Err(e) => classify_dns_error(&e),
            };
            let (lock, cvar) = &*worker_slot;
            let mut slot = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.state == LookupState::Abandoned {
                slot.state = LookupState::Free;
                slot.outcome = None;
            } else {
                slot.outcome = Some(outcome);
                slot.state = LookupState::Done;
                cvar.notify_one();
            }
        });

    if let Err(e) = spawn_res {
        let mut slot = slot_arc
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.state = LookupState::Free;
        slot.outcome = None;
        return Err(NetErr::Broken(e.to_string()));
    }

    let (lock, cvar) = &*slot_arc;
    let mut slot = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while slot.state == LookupState::Running {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            slot.state = LookupState::Abandoned;
            return Err(NetErr::Closed);
        }
        let now = Instant::now();
        if now >= deadline {
            slot.state = LookupState::Abandoned;
            return Err(NetErr::TimedOut);
        }
        let remaining = deadline - now;
        let wait = if cancel.is_some() {
            remaining.min(Duration::from_millis(20))
        } else {
            remaining
        };
        let (guard, _) = cvar
            .wait_timeout(slot, wait)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot = guard;
    }
    let Some(outcome) = slot.outcome.take() else {
        slot.state = LookupState::Free;
        return Err(NetErr::Broken(
            "lookup completed without outcome".to_string(),
        ));
    };
    slot.state = LookupState::Free;
    drop(slot);

    match outcome {
        LookupOutcome::Addresses(addrs) => Ok(addrs),
        LookupOutcome::UnknownHost => Err(NetErr::UnknownHost),
        LookupOutcome::Broken(msg) => Err(NetErr::Broken(msg)),
    }
}

fn host_named(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.len() <= MO_LIMIT_HOST_NAME as usize && !bytes.contains(&0)
}

fn parse_port_digits(bytes: &[u8]) -> Option<u16> {
    if bytes.is_empty() || bytes.len() > 5 {
        return None;
    }
    let mut port: u32 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        port = port * 10 + u32::from(b - b'0');
    }
    if (1..=65535).contains(&port) {
        Some(port as u16)
    } else {
        None
    }
}

fn parse_target(s: &str) -> Option<TargetRule> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.contains(&0) {
        return None;
    }
    let (host_bytes, port) = if bytes[0] == b'[' {
        let close = bytes[1..].iter().position(|&b| b == b']')? + 1;
        if close == 1 {
            return None;
        }
        let inner = &bytes[1..close];
        if inner.contains(&b'[') || !inner.contains(&b':') {
            return None;
        }
        let consumed = close + 1;
        let port = if consumed < bytes.len() {
            if bytes[consumed] != b':' {
                return None;
            }
            parse_port_digits(&bytes[consumed + 1..])?
        } else {
            0
        };
        (inner, port)
    } else {
        if bytes.contains(&b'[') || bytes.contains(&b']') {
            return None;
        }
        let mut colons = 0usize;
        let mut last_colon = 0usize;
        for (i, &b) in bytes.iter().enumerate() {
            if b == b':' {
                colons += 1;
                last_colon = i;
            }
        }
        if colons == 1 {
            let port = parse_port_digits(&bytes[last_colon + 1..])?;
            (&bytes[..last_colon], port)
        } else {
            (bytes, 0)
        }
    };
    if !host_named(host_bytes) {
        return None;
    }
    let host_str = std::str::from_utf8(host_bytes).ok()?.to_ascii_lowercase();
    Some(TargetRule {
        host: host_str,
        port,
    })
}

fn push_unique_rule(rules: &mut Vec<TargetRule>, rule: TargetRule) {
    if !rules.contains(&rule) {
        rules.push(rule);
    }
}

fn is_global_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    !(o[0] == 0
        || o[0] == 10
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        || o[0] == 127
        || (o[0] == 169 && o[1] == 254)
        || (o[0] == 172 && (o[1] & 0xf0) == 16)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || (o[0] == 192 && o[1] == 0 && o[2] == 2)
        || (o[0] == 192 && o[1] == 168)
        || (o[0] == 198 && (o[1] & 0xfe) == 18)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
        || o[0] >= 224)
}

fn is_global_ipv6(ip: std::net::Ipv6Addr) -> bool {
    let s = ip.segments();
    if s[0..6] == [0, 0, 0, 0, 0, 0] {
        return false;
    }
    if s[0..4] == [0, 0, 0, 0] && s[4] == 0xffff && s[5] == 0 {
        return false;
    }
    if (s[0] & 0xfe00) == 0xfc00
        || (s[0] & 0xffc0) == 0xfe80
        || (s[0] & 0xff00) == 0xff00
        || (s[0] == 0x2001 && s[1] == 0x0db8)
        || s[0] == 0x2002
        || (s[0] == 0x2001 && s[1] == 0x0000)
    {
        return false;
    }
    if s[0] == 0x0064 && s[1] == 0xff9b {
        if s[2] == 0x0001 {
            return false;
        }
        if s[2..6] == [0, 0, 0, 0] {
            let embedded = std::net::Ipv4Addr::from((u32::from(s[6]) << 16) | u32::from(s[7]));
            return is_global_ipv4(embedded);
        }
    }
    true
}

fn is_global_ip(ip: std::net::IpAddr) -> bool {
    match ip.to_canonical() {
        std::net::IpAddr::V4(v4) => is_global_ipv4(v4),
        std::net::IpAddr::V6(v6) => is_global_ipv6(v6),
    }
}

fn is_resolved_ip_allowed(
    host: &str,
    port: u16,
    ip: std::net::IpAddr,
    allowed: &Option<Vec<TargetRule>>,
) -> bool {
    let canonical = ip.to_canonical();
    if is_global_ip(canonical) {
        return true;
    }
    let Some(rules) = allowed else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    rules.iter().any(|rule| {
        if rule.host != lower || (rule.port != 0 && rule.port != port) {
            return false;
        }
        if rule.host == "localhost" && canonical.is_loopback() {
            return true;
        }
        rule.host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|literal| literal.to_canonical() == canonical)
    })
}

fn filter_allowed_addresses(
    host: &str,
    port: u16,
    addresses: Vec<SocketAddr>,
    allowed: &Option<Vec<TargetRule>>,
) -> Result<Vec<SocketAddr>, NetErr> {
    let filtered: Vec<SocketAddr> = addresses
        .into_iter()
        .filter(|addr| is_resolved_ip_allowed(host, port, addr.ip(), allowed))
        .collect();
    if filtered.is_empty() {
        return Err(NetErr::Refused);
    }
    Ok(filtered)
}

fn is_host_allowed(allowed: &Option<Vec<TargetRule>>, host: &str, port: u16) -> bool {
    let Some(rules) = allowed else {
        return true;
    };
    if !host_named(host.as_bytes()) {
        return false;
    }
    let lower = host.to_ascii_lowercase();
    rules
        .iter()
        .any(|r| r.host == lower && (r.port == 0 || r.port == port))
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LoopbackAccess {
    Denied,
    AllPorts,
    Ports(Vec<u16>),
}

pub(crate) fn network_loopback_access(cap_val: &Value, require_real: bool) -> LoopbackAccess {
    let net = crate::downcast_cap::<NetworkCap>(cap_val, "Network capability");
    let allowed = match net {
        NetworkCap::Real { allowed, .. } => allowed,
        NetworkCap::Fake { allowed, .. } | NetworkCap::FakeScripted { allowed, .. } => {
            if require_real {
                return LoopbackAccess::Denied;
            }
            allowed
        }
    };
    let Some(rules) = allowed else {
        return LoopbackAccess::Denied;
    };
    let mut ports = Vec::new();
    let mut any_loopback = false;
    for r in rules.iter().filter(|r| is_loopback_host(&r.host)) {
        any_loopback = true;
        if r.port == 0 {
            return LoopbackAccess::AllPorts;
        }
        ports.push(r.port);
    }
    if !any_loopback {
        return LoopbackAccess::Denied;
    }
    ports.sort_unstable();
    ports.dedup();
    LoopbackAccess::Ports(ports)
}

#[cfg(unix)]
fn wait_fd_interruptible(
    fd: std::os::fd::BorrowedFd<'_>,
    events: rustix::event::PollFlags,
    deadline: Instant,
    stopping: Option<&AtomicBool>,
) -> Result<(), NetErr> {
    use rustix::event::{PollFd, Timespec, poll};
    use rustix::io::Errno;

    loop {
        if stopping.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(NetErr::Closed);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(NetErr::TimedOut);
        }
        let rem = deadline - now;
        let slice = if stopping.is_some() {
            rem.min(Duration::from_millis(200))
        } else {
            rem
        };
        let ts = Timespec {
            tv_sec: i64::try_from(slice.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(slice.subsec_nanos()),
        };
        let mut fds = [PollFd::new(&fd, events)];
        match poll(&mut fds, Some(&ts)) {
            Ok(n) if n > 0 => return Ok(()),
            Ok(_) => continue,
            Err(Errno::INTR) => continue,
            Err(e) => return Err(NetErr::Broken(e.to_string())),
        }
    }
}

#[cfg(unix)]
fn open_tcp_interruptible(
    addrs: &[SocketAddr],
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<TcpStream, NetErr> {
    use rustix::event::PollFlags;
    use rustix::io::Errno;
    use rustix::net::{AddressFamily, SocketFlags, SocketType, connect, socket_with, sockopt};

    let mut error = NetErr::Refused;
    for address in addrs {
        if cancel.load(Ordering::Relaxed) {
            return Err(NetErr::Closed);
        }
        let family = if address.is_ipv4() {
            AddressFamily::INET
        } else {
            AddressFamily::INET6
        };
        #[cfg(target_vendor = "apple")]
        let opened =
            socket_with(family, SocketType::STREAM, SocketFlags::empty(), None).and_then(|fd| {
                rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
                rustix::fs::fcntl_setfl(&fd, rustix::fs::OFlags::NONBLOCK)?;
                Ok(fd)
            });
        #[cfg(not(target_vendor = "apple"))]
        let opened = socket_with(
            family,
            SocketType::STREAM,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        );
        let fd = match opened {
            Ok(fd) => fd,
            Err(err) => {
                error = NetErr::Broken(err.to_string());
                continue;
            }
        };
        let connected = match connect(&fd, address) {
            Err(Errno::INPROGRESS | Errno::INTR) => {
                wait_fd_interruptible(fd.as_fd(), PollFlags::OUT, deadline, Some(cancel))?;
                sockopt::socket_error(&fd).and_then(|result| result)
            }
            result => result,
        };
        match connected {
            Ok(()) => return Ok(TcpStream::from(fd)),
            Err(Errno::CONNREFUSED) => error = NetErr::Refused,
            Err(err) => error = NetErr::Broken(err.to_string()),
        }
    }
    Err(error)
}

fn open_tcp_socket(addrs: &[SocketAddr], deadline: Instant) -> Result<TcpStream, NetErr> {
    let mut refused = false;
    let mut last_err: Option<io::Error> = None;

    for addr in addrs {
        let now = Instant::now();
        if now >= deadline {
            return Err(NetErr::TimedOut);
        }
        let rem = deadline - now;
        match TcpStream::connect_timeout(addr, rem) {
            Ok(stream) => {
                stream
                    .set_nonblocking(true)
                    .map_err(|e| NetErr::Broken(e.to_string()))?;
                return Ok(stream);
            }
            Err(e) if e.kind() == ErrorKind::TimedOut => return Err(NetErr::TimedOut),
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
                refused = true;
                last_err = Some(e);
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }

    if refused {
        Err(NetErr::Refused)
    } else {
        let msg = last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "connection failed".to_string());
        Err(NetErr::Broken(msg))
    }
}

fn load_pem_certs_from_file(path: &Path, store: &mut RootCertStore) -> Result<usize, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(file);
    let mut loaded = 0usize;
    for cert_res in rustls_pemfile::certs(&mut reader) {
        let cert: CertificateDer<'static> = cert_res.map_err(|e| e.to_string())?;
        if store.add(cert).is_ok() {
            loaded += 1;
        }
    }
    Ok(loaded)
}

#[derive(PartialEq, Eq)]
struct EnvRootStoreKey {
    cert_file: Option<std::ffi::OsString>,
    cert_dir: Option<std::ffi::OsString>,
    file_stamp: Option<(u64, Option<std::time::SystemTime>)>,
    dir_stamp: Option<Option<std::time::SystemTime>>,
}

struct EnvRootStoreCache {
    key: EnvRootStoreKey,
    store: Arc<RootCertStore>,
}

static ENV_ROOT_STORE_CACHE: std::sync::LazyLock<std::sync::Mutex<Option<EnvRootStoreCache>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

static DEFAULT_ROOT_STORE: std::sync::LazyLock<Result<Arc<RootCertStore>, String>> =
    std::sync::LazyLock::new(|| {
        let mut store = RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        let (added, _) = store.add_parsable_certificates(native.certs);
        if added == 0 {
            store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }
        if store.is_empty() {
            return Err("could not load root certificates".to_string());
        }
        Ok(Arc::new(store))
    });

fn load_root_store() -> Result<Arc<RootCertStore>, NetErr> {
    let cert_file = std::env::var_os("SSL_CERT_FILE").filter(|v| !v.is_empty());
    let cert_dir = std::env::var_os("SSL_CERT_DIR").filter(|v| !v.is_empty());

    if cert_file.is_some() || cert_dir.is_some() {
        let file_stamp = cert_file
            .as_ref()
            .and_then(|f| std::fs::metadata(Path::new(f)).ok())
            .map(|m| (m.len(), m.modified().ok()));
        let dir_stamp = cert_dir
            .as_ref()
            .and_then(|d| std::fs::metadata(Path::new(d)).ok())
            .map(|m| m.modified().ok());
        let key = EnvRootStoreKey {
            cert_file: cert_file.clone(),
            cert_dir: cert_dir.clone(),
            file_stamp,
            dir_stamp,
        };
        if let Some(cached) = ENV_ROOT_STORE_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            && cached.key == key
        {
            return Ok(Arc::clone(&cached.store));
        }

        let mut store = RootCertStore::empty();
        let mut loaded = 0usize;
        if let Some(ref f) = cert_file {
            match load_pem_certs_from_file(Path::new(f), &mut store) {
                Ok(n) => loaded += n,
                Err(_) if cert_dir.is_none() => {
                    return Err(NetErr::Certificate(
                        "could not load root certificates".to_string(),
                    ));
                }
                Err(_) => {}
            }
        }
        if let Some(ref d) = cert_dir
            && let Ok(entries) = std::fs::read_dir(Path::new(d))
        {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && let Ok(n) = load_pem_certs_from_file(&p, &mut store)
                {
                    loaded += n;
                }
            }
        }
        if loaded == 0 {
            return Err(NetErr::Certificate(
                "could not load root certificates".to_string(),
            ));
        }
        let arc = Arc::new(store);
        *ENV_ROOT_STORE_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(EnvRootStoreCache {
            key,
            store: Arc::clone(&arc),
        });
        return Ok(arc);
    }

    match &*DEFAULT_ROOT_STORE {
        Ok(store) => Ok(Arc::clone(store)),
        Err(msg) => Err(NetErr::Certificate(msg.clone())),
    }
}

fn map_rustls_error(err: rustls::Error) -> NetErr {
    map_rustls_error_for_host(err, false)
}

fn map_rustls_error_for_host(err: rustls::Error, is_ip: bool) -> NetErr {
    match err {
        rustls::Error::InvalidCertificate(cert_err) => {
            let reason = match cert_err {
                CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
                    "certificate has expired".to_string()
                }
                CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
                    "certificate is not yet valid".to_string()
                }
                CertificateError::NotValidForName
                | CertificateError::NotValidForNameContext { .. } => {
                    if is_ip {
                        "IP address mismatch".to_string()
                    } else {
                        "hostname mismatch".to_string()
                    }
                }
                CertificateError::UnknownIssuer => {
                    "self-signed certificate or unknown issuer".to_string()
                }
                other => {
                    let dbg = format!("{other:?}");
                    if dbg.contains("CaUsedAsEndEntity") {
                        "self-signed certificate (CA used as end entity)".to_string()
                    } else {
                        format!("certificate verification failed: {dbg}")
                    }
                }
            };
            NetErr::Certificate(reason)
        }
        rustls::Error::AlertReceived(
            AlertDescription::BadCertificate
            | AlertDescription::UnsupportedCertificate
            | AlertDescription::CertificateRevoked
            | AlertDescription::CertificateExpired
            | AlertDescription::CertificateUnknown
            | AlertDescription::UnknownCA
            | AlertDescription::BadCertificateStatusResponse
            | AlertDescription::CertificateRequired,
        ) => NetErr::Certificate(err.to_string()),
        rustls::Error::AlertReceived(AlertDescription::CloseNotify) => NetErr::Closed,
        other => NetErr::Broken(other.to_string()),
    }
}

fn tls_flush_writes_interruptible(
    tls: &mut RealTls,
    deadline: Instant,
    stopping: Option<&AtomicBool>,
) -> Result<(), NetErr> {
    while tls.conn.wants_write() {
        if stopping.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(NetErr::Closed);
        }
        match tls.conn.write_tls(&mut tls.stream) {
            Ok(0) => return Err(NetErr::Closed),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                #[cfg(unix)]
                wait_fd_interruptible(
                    tls.stream.as_fd(),
                    rustix::event::PollFlags::OUT,
                    deadline,
                    stopping,
                )?;
                #[cfg(not(unix))]
                if Instant::now() >= deadline {
                    return Err(NetErr::TimedOut);
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset) => {
                return Err(NetErr::Closed);
            }
            Err(e) => return Err(NetErr::Broken(e.to_string())),
        }
    }
    Ok(())
}

fn tls_handshake(
    stream: TcpStream,
    host: &str,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<RealTls, NetErr> {
    let root_store = load_root_store()?;
    tls_handshake_with_store(stream, host, deadline, root_store, cancel)
}

fn tls_handshake_with_store(
    stream: TcpStream,
    host: &str,
    deadline: Instant,
    root_store: Arc<RootCertStore>,
    cancel: Option<&AtomicBool>,
) -> Result<RealTls, NetErr> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|e| NetErr::Broken(e.to_string()))?
        .with_root_certificates(root_store)
        .with_no_client_auth();

    let server_name = ServerName::try_from(host.to_string())
        .map_err(|_| NetErr::Broken("TLS host setup failed".to_string()))?;
    let is_ip = matches!(server_name, ServerName::IpAddress(_));

    let mut conn = ClientConnection::new(Arc::new(config), server_name)
        .map_err(|e| NetErr::Broken(e.to_string()))?;
    conn.set_buffer_limit(Some(OUTBOUND_TLS_BUF_LIMIT));

    let mut tls = RealTls { stream, conn };

    while tls.conn.is_handshaking() {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(NetErr::Closed);
        }
        if Instant::now() >= deadline {
            return Err(NetErr::TimedOut);
        }
        if tls.conn.wants_write() {
            match tls.conn.write_tls(&mut tls.stream) {
                Ok(0) => return Err(NetErr::Closed),
                Ok(_) => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    #[cfg(unix)]
                    {
                        let mut flags = rustix::event::PollFlags::OUT;
                        if tls.conn.wants_read() {
                            flags |= rustix::event::PollFlags::IN;
                        }
                        wait_fd_interruptible(tls.stream.as_fd(), flags, deadline, cancel)?;
                    }
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(e.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset) =>
                {
                    return Err(NetErr::Closed);
                }
                Err(e) => return Err(NetErr::Broken(e.to_string())),
            }
        }
        if tls.conn.wants_read() {
            match tls.conn.read_tls(&mut tls.stream) {
                Ok(0) => return Err(NetErr::Closed),
                Ok(_) => {
                    tls.conn
                        .process_new_packets()
                        .map_err(|e| map_rustls_error_for_host(e, is_ip))?;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    #[cfg(unix)]
                    wait_fd_interruptible(
                        tls.stream.as_fd(),
                        rustix::event::PollFlags::IN,
                        deadline,
                        cancel,
                    )?;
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
                    return Err(NetErr::Closed);
                }
                Err(e) => return Err(NetErr::Broken(e.to_string())),
            }
        }
    }

    tls_flush_writes_interruptible(&mut tls, deadline, cancel)?;
    Ok(tls)
}

fn real_send_all(
    conn: &mut RealConnection,
    bytes: &[u8],
    cancel: Option<&AtomicBool>,
) -> Result<(), NetErr> {
    let deadline = conn.op_deadline();
    let socket = conn.socket.as_mut().ok_or(NetErr::Closed)?;
    transport_send_all(&mut socket.transport, bytes, deadline, cancel)
}

#[cfg(unix)]
fn send_plain(
    socket: std::os::fd::BorrowedFd<'_>,
    mut bytes: &[u8],
    deadline: Instant,
    stopping: Option<&AtomicBool>,
) -> Result<(), NetErr> {
    use rustix::event::PollFlags;
    use rustix::io::Errno;
    use rustix::net::{SendFlags, send};
    #[cfg(target_os = "linux")]
    let flags = SendFlags::NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = SendFlags::empty();
    while !bytes.is_empty() {
        wait_fd_interruptible(socket, PollFlags::OUT, deadline, stopping)?;
        match send(socket, bytes, flags) {
            Ok(0) | Err(Errno::PIPE | Errno::CONNRESET) => return Err(NetErr::Closed),
            Ok(sent) => bytes = &bytes[sent..],
            Err(Errno::INTR) => {}
            Err(error) if error == Errno::AGAIN || error == Errno::WOULDBLOCK => {}
            Err(error) => return Err(NetErr::Broken(error.to_string())),
        }
    }
    Ok(())
}

fn transport_send_all(
    transport: &mut RealTransport,
    bytes: &[u8],
    deadline: Instant,
    stopping: Option<&AtomicBool>,
) -> Result<(), NetErr> {
    if stopping.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(NetErr::Closed);
    }
    if Instant::now() >= deadline {
        return Err(NetErr::TimedOut);
    }
    if bytes.is_empty() {
        return Ok(());
    }
    match transport {
        #[cfg(unix)]
        RealTransport::Plain(stream) => send_plain(stream.as_fd(), bytes, deadline, stopping),
        #[cfg(not(unix))]
        RealTransport::Plain(stream) => stream
            .write_all(bytes)
            .map_err(|error| NetErr::Broken(error.to_string())),
        #[cfg(target_os = "linux")]
        RealTransport::Unix(stream) => send_plain(stream.as_fd(), bytes, deadline, stopping),
        RealTransport::Tls(tls) => {
            let mut written = 0usize;
            while written < bytes.len() {
                let n = tls
                    .conn
                    .writer()
                    .write(&bytes[written..])
                    .map_err(|e| NetErr::Broken(e.to_string()))?;
                written += n;
                tls_flush_writes_interruptible(tls, deadline, stopping)?;
            }
            Ok(())
        }
    }
}

fn real_receive_some(
    conn: &mut RealConnection,
    buf: &mut [u8],
    cancel: Option<&AtomicBool>,
) -> Result<usize, NetErr> {
    let deadline = conn.op_deadline();
    let socket = conn.socket.as_mut().ok_or(NetErr::Closed)?;
    transport_receive_some(&mut socket.transport, buf, deadline, cancel)
}

#[cfg(unix)]
fn receive_plain(
    stream: &mut (impl Read + AsFd),
    buf: &mut [u8],
    deadline: Instant,
    stopping: Option<&AtomicBool>,
) -> Result<usize, NetErr> {
    loop {
        wait_fd_interruptible(
            stream.as_fd(),
            rustix::event::PollFlags::IN,
            deadline,
            stopping,
        )?;
        match stream.read(buf) {
            Ok(count) => return Ok(count),
            Err(error) if error.kind() == ErrorKind::ConnectionReset => return Err(NetErr::Closed),
            Err(error)
                if matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
            Err(error) => return Err(NetErr::Broken(error.to_string())),
        }
    }
}

fn transport_receive_some(
    transport: &mut RealTransport,
    buf: &mut [u8],
    deadline: Instant,
    stopping: Option<&AtomicBool>,
) -> Result<usize, NetErr> {
    if stopping.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(NetErr::Closed);
    }
    if Instant::now() >= deadline {
        return Err(NetErr::TimedOut);
    }
    match transport {
        #[cfg(unix)]
        RealTransport::Plain(stream) => receive_plain(stream, buf, deadline, stopping),
        #[cfg(not(unix))]
        RealTransport::Plain(stream) => stream
            .read(buf)
            .map_err(|error| NetErr::Broken(error.to_string())),
        #[cfg(target_os = "linux")]
        RealTransport::Unix(stream) => receive_plain(stream, buf, deadline, stopping),
        RealTransport::Tls(tls) => loop {
            if stopping.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err(NetErr::Closed);
            }
            match tls.conn.reader().read(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset
                    ) =>
                {
                    return Err(NetErr::Closed);
                }
                Err(e) => return Err(NetErr::Broken(e.to_string())),
            }

            if tls.conn.wants_write() {
                tls_flush_writes_interruptible(tls, deadline, stopping)?;
            }

            match tls.conn.read_tls(&mut tls.stream) {
                Ok(0) => {
                    let _ = tls.conn.process_new_packets().map_err(map_rustls_error)?;
                    match tls.conn.reader().read(buf) {
                        Ok(n) => return Ok(n),
                        Err(e) if e.kind() == ErrorKind::WouldBlock => return Err(NetErr::Closed),
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset
                            ) =>
                        {
                            return Err(NetErr::Closed);
                        }
                        Err(e) => return Err(NetErr::Broken(e.to_string())),
                    }
                }
                Ok(_) => {
                    tls.conn.process_new_packets().map_err(map_rustls_error)?;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    #[cfg(unix)]
                    wait_fd_interruptible(
                        tls.stream.as_fd(),
                        rustix::event::PollFlags::IN,
                        deadline,
                        stopping,
                    )?;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe) =>
                {
                    return Err(NetErr::Closed);
                }
                Err(e) => return Err(NetErr::Broken(e.to_string())),
            }
        },
    }
}

fn quote_line(out: &mut String, line: Option<&[u8]>) {
    let Some(bytes) = line else {
        out.push_str("nothing more");
        return;
    };
    out.push('"');
    let cap = MO_LIMIT_FAKE_QUOTE as usize;
    for &b in bytes.iter().take(cap) {
        match b {
            b'\r' => out.push_str("\\r"),
            b'\n' => out.push_str("\\n"),
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7e => out.push(b as char),
            _ => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.push_str("\\x");
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0xf) as usize] as char);
            }
        }
    }
    if bytes.len() > cap {
        out.push_str("...\"");
    } else {
        out.push('"');
    }
}

fn next_line<'a>(bytes: &'a [u8], at: &mut usize) -> Option<&'a [u8]> {
    if *at >= bytes.len() {
        return None;
    }
    let rest = &bytes[*at..];
    let len = match rest.iter().position(|&b| b == b'\n') {
        Some(pos) => pos + 1,
        None => rest.len(),
    };
    let line = &rest[..len];
    *at += len;
    Some(line)
}

fn describe_fake_mismatch(replies: &FakePeerReplies, sent: &[u8]) -> String {
    let mut out = String::new();
    let mut at = 0usize;
    let Some(mut first) = next_line(sent, &mut at) else {
        return "no reply for a connection that sent nothing".to_string();
    };
    while let Some(&last) = first.last() {
        if last == b'\n' || last == b'\r' {
            first = &first[..first.len() - 1];
        } else {
            break;
        }
    }
    out.push_str("no reply for ");
    quote_line(&mut out, Some(first));

    let mut most = 0u32;
    let mut was: Option<&[u8]> = None;
    let mut wanted: Option<&[u8]> = None;

    for (key, _) in replies {
        let held = key.as_slice();
        let mut mine = 0usize;
        let mut theirs = 0usize;
        let mut shared = 0u32;
        let mut a = next_line(sent, &mut mine);
        let mut b = next_line(held, &mut theirs);
        while a.is_some() && a == b {
            shared += 1;
            a = next_line(sent, &mut mine);
            b = next_line(held, &mut theirs);
        }
        if shared > most {
            most = shared;
            was = a;
            wanted = b;
        }
    }
    if most == 0 {
        return out;
    }
    out.push_str(": sent ");
    quote_line(&mut out, was);
    out.push_str(", expected ");
    quote_line(&mut out, wanted);
    out
}

fn client_frames(conn: &ConnectionCap) -> std::cell::RefMut<'_, ClientFrames> {
    match conn {
        ConnectionCap::Real(state) => {
            std::cell::RefMut::map(state.borrow_mut(), |conn| &mut conn.websocket)
        }
        ConnectionCap::Fake(state) => {
            std::cell::RefMut::map(state.borrow_mut(), |conn| &mut conn.websocket)
        }
        ConnectionCap::Scripted(state) => {
            std::cell::RefMut::map(state.borrow_mut(), |conn| &mut conn.websocket)
        }
    }
}

fn websocket_entropy_failed(_: getrandom::Error) -> HostError {
    HostError::Internal {
        reason: "internal error: WebSocket randomness unavailable",
    }
}

fn make_network_ok(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    value: Value,
) -> Result<Value, HostError> {
    let ok_tag = find_case_tag(types, result_ty, "Ok");
    Ok(heap.make_case(types, result_ty, ok_tag, vec![value])?)
}

fn make_network_error(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    err: NetErr,
    host_val: &Value,
    port: i64,
) -> Result<Value, HostError> {
    let err_tag = find_case_tag(types, result_ty, "Error");
    let err_ty = types.get(result_ty).cases[err_tag as usize].fields[0].ty;
    let err_val = match err {
        NetErr::TimedOut => {
            let tag = find_case_tag(types, err_ty, "TimedOut");
            heap.make_case(types, err_ty, tag, Vec::new())?
        }
        NetErr::Closed => {
            let tag = find_case_tag(types, err_ty, "Closed");
            heap.make_case(types, err_ty, tag, Vec::new())?
        }
        NetErr::Refused => {
            let tag = find_case_tag(types, err_ty, "Refused");
            heap.make_case(types, err_ty, tag, vec![host_val.clone(), Value::Int(port)])?
        }
        NetErr::UnknownHost => {
            let tag = find_case_tag(types, err_ty, "UnknownHost");
            heap.make_case(types, err_ty, tag, vec![host_val.clone()])?
        }
        NetErr::Broken(reason) => {
            let tag = find_case_tag(types, err_ty, "Broken");
            let text = heap.alloc_text(reason)?;
            heap.make_case(types, err_ty, tag, vec![text])?
        }
        NetErr::Certificate(reason) => {
            let tag = find_case_tag(types, err_ty, "Certificate");
            let text = heap.alloc_text(reason)?;
            heap.make_case(types, err_ty, tag, vec![text])?
        }
    };
    Ok(heap.make_case(types, result_ty, err_tag, vec![err_val])?)
}

fn parse_sent_http_request(
    sent: &[u8],
    secure: bool,
    default_host: &str,
    port: u16,
) -> (RecordedCallEntry, String) {
    let scheme = if secure { "https" } else { "http" };
    let host = if default_host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{default_host}]")
    } else {
        default_host.to_string()
    };
    let default_auth = if (secure && port == 443) || (!secure && port == 80) {
        host
    } else {
        format!("{host}:{port}")
    };
    let Some(cut) = sent.windows(4).position(|w| w == b"\r\n\r\n") else {
        let url = format!("{scheme}://{default_auth}/");
        return (
            RecordedCallEntry {
                method: String::new(),
                url,
                headers: Vec::new(),
                body: sent.to_vec(),
            },
            "/".to_string(),
        );
    };
    let head = String::from_utf8_lossy(&sent[..cut]);
    let body = sent[cut + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let raw_target = parts.next().unwrap_or("/");
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let trimmed = val.trim().to_string();
            headers.push((name.to_string(), trimmed));
        }
    }
    let authority = default_auth;
    let path = if raw_target.starts_with('/') {
        raw_target.to_string()
    } else {
        format!("/{raw_target}")
    };
    let url = format!("{scheme}://{authority}{path}");
    (
        RecordedCallEntry {
            method,
            url,
            headers,
            body,
        },
        path,
    )
}

pub(crate) fn parse_allowed_hosts(hosts: &[String]) -> Result<Vec<TargetRule>, String> {
    let mut rules = Vec::new();
    for raw in hosts {
        let rule =
            parse_target(raw).ok_or_else(|| format!("invalid allowed host target: \"{raw}\""))?;
        push_unique_rule(&mut rules, rule);
    }
    Ok(rules)
}

pub(crate) fn worker_allowed_hosts(cap: &Value) -> Option<Option<Vec<TargetRule>>> {
    match crate::downcast_cap::<NetworkCap>(cap, "Network capability") {
        NetworkCap::Real { allowed, .. } => Some(allowed.clone()),
        _ => None,
    }
}

pub(crate) fn make_real_network_restricted(
    heap: &Heap,
    ty: u32,
    allowed: Option<Vec<TargetRule>>,
    registry: &Arc<ConnectionPoolRegistry>,
) -> Result<Value, HostError> {
    Ok(heap.alloc_capability(
        Capability::Network,
        ty,
        Rc::new(NetworkCap::Real {
            allowed,
            pool: registry.new_pool(),
            registry: Arc::clone(registry),
        }),
    )?)
}

pub(crate) fn fork_fake_network(cap: &Value) -> Option<SharedFakeNetwork> {
    match crate::downcast_cap::<NetworkCap>(cap, "Network capability") {
        NetworkCap::Fake {
            peers,
            recorded,
            allowed,
        } => Some(SharedFakeNetwork::Peers {
            peers: Rc::clone(peers),
            recorded: Rc::clone(recorded),
            allowed: allowed.clone(),
        }),
        NetworkCap::FakeScripted { state, allowed } => Some(SharedFakeNetwork::Scripted {
            state: Rc::clone(state),
            allowed: allowed.clone(),
        }),
        NetworkCap::Real { .. } => None,
    }
}

pub(crate) fn restore_fake_network(
    heap: &Heap,
    ty: u32,
    shared: &SharedFakeNetwork,
) -> Result<Value, HostError> {
    let cap = match shared {
        SharedFakeNetwork::Peers {
            peers,
            recorded,
            allowed,
        } => NetworkCap::Fake {
            peers: Rc::clone(peers),
            recorded: Rc::clone(recorded),
            allowed: allowed.clone(),
        },
        SharedFakeNetwork::Scripted { state, allowed } => NetworkCap::FakeScripted {
            state: Rc::clone(state),
            allowed: allowed.clone(),
        },
    };
    Ok(heap.alloc_capability(Capability::Network, ty, Rc::new(cap))?)
}

fn extract_scripted_net_error(
    heap: &Heap,
    types: &TypeTable,
    err_ty: u32,
    err_val: &Value,
) -> ScriptedNetErr {
    let tag = err_val.as_tag();
    let case_name = types.get(err_ty).cases[tag as usize].name.as_str();
    match case_name {
        "UnknownHost" => ScriptedNetErr::UnknownHost(
            heap.extract_case_field(types, err_ty, err_val, tag, 0)
                .as_text()
                .to_owned(),
        ),
        "Refused" => ScriptedNetErr::Refused(
            heap.extract_case_field(types, err_ty, err_val, tag, 0)
                .as_text()
                .to_owned(),
            heap.extract_case_field(types, err_ty, err_val, tag, 1)
                .as_int(),
        ),
        "TimedOut" => ScriptedNetErr::TimedOut,
        "Closed" => ScriptedNetErr::Closed,
        "Broken" => ScriptedNetErr::Broken(
            heap.extract_case_field(types, err_ty, err_val, tag, 0)
                .as_text()
                .to_owned(),
        ),
        _ => ScriptedNetErr::Certificate(
            heap.extract_case_field(types, err_ty, err_val, tag, 0)
                .as_text()
                .to_owned(),
        ),
    }
}

fn matches_network_error_type(types: &TypeTable, ty: u32) -> bool {
    let Some(t) = types.items.get(ty as usize) else {
        return false;
    };
    const NAMES: [&str; 6] = [
        "UnknownHost",
        "Refused",
        "TimedOut",
        "Closed",
        "Broken",
        "Certificate",
    ];
    const COUNTS: [usize; 6] = [1, 2, 0, 0, 1, 1];
    if t.kind != mo_bytecode::TypeKind::Choice || t.cases.len() != 6 {
        return false;
    }
    for (i, c) in t.cases.iter().enumerate() {
        if c.name != NAMES[i] || c.fields.len() != COUNTS[i] {
            return false;
        }
        if COUNTS[i] >= 1 && types.get(c.fields[0].ty).kind != mo_bytecode::TypeKind::Text {
            return false;
        }
        if COUNTS[i] == 2 && types.get(c.fields[1].ty).kind != mo_bytecode::TypeKind::Int {
            return false;
        }
    }
    true
}

fn matches_scripted_reply_type(types: &TypeTable, ty: u32) -> bool {
    let Some(t) = types.items.get(ty as usize) else {
        return false;
    };
    if t.kind != mo_bytecode::TypeKind::Choice || t.cases.len() != 3 {
        return false;
    }
    let c0 = &t.cases[0];
    let c1 = &t.cases[1];
    let c2 = &t.cases[2];
    c0.name == "ReplyBytes"
        && c0.fields.len() == 1
        && types.get(c0.fields[0].ty).kind == mo_bytecode::TypeKind::Bytes
        && c1.name == "ReplyFail"
        && c1.fields.len() == 1
        && matches_network_error_type(types, c1.fields[0].ty)
        && c2.name == "ReplyTruncateAfter"
        && c2.fields.len() == 1
        && types.get(c2.fields[0].ty).kind == mo_bytecode::TypeKind::Int
}

pub(crate) fn network_fake(heap: &Heap, result_ty: u32, peers: Value) -> Result<Value, HostError> {
    let mut map = std::collections::HashMap::new();
    for (peer_key, peer_replies) in peers.as_map().iter() {
        let mut pairs = Vec::new();
        for (req, resp) in peer_replies.as_map().iter() {
            pairs.push((req.as_bytes().to_vec(), resp.as_bytes().to_vec()));
        }
        map.insert(peer_key.as_text().to_owned(), Rc::new(pairs));
    }
    Ok(heap.alloc_capability(
        Capability::Network,
        result_ty,
        Rc::new(NetworkCap::Fake {
            peers: Rc::new(map),
            recorded: Rc::new(RefCell::new(Vec::new())),
            allowed: None,
        }),
    )?)
}

fn find_scripted_reply_type(types: &TypeTable) -> Option<u32> {
    types
        .items
        .iter()
        .enumerate()
        .find(|(i, t)| {
            t.name.as_deref() == Some("Network.ScriptedReply")
                && matches_scripted_reply_type(types, *i as u32)
        })
        .or_else(|| {
            types
                .items
                .iter()
                .enumerate()
                .find(|(i, _)| matches_scripted_reply_type(types, *i as u32))
        })
        .map(|(i, _)| i as u32)
}

pub(crate) fn network_fake_scripted(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    scripts_val: &Value,
) -> Result<Value, HostError> {
    let reply_ty = find_scripted_reply_type(types).ok_or(HostError::Internal {
        reason: "missing Network.ScriptedReply type",
    })?;
    let err_ty = types.get(reply_ty).cases[1].fields[0].ty;
    let mut scripts = Vec::new();
    for script_rec in scripts_val.as_list().iter() {
        let method = heap.extract_field(script_rec, 0).as_text().to_string();
        let url_prefix = heap.extract_field(script_rec, 1).as_text().to_string();
        let replies_val = heap.extract_field(script_rec, 2);
        let mut replies = Vec::new();
        for reply_val in replies_val.as_list().iter() {
            let tag = reply_val.as_tag();
            let item = match tag {
                0 => {
                    let bytes = heap.extract_case_field(types, reply_ty, reply_val, 0, 0);
                    ScriptedReply::Respond(bytes.as_bytes().to_vec())
                }
                1 => {
                    let err_val = heap.extract_case_field(types, reply_ty, reply_val, 1, 0);
                    ScriptedReply::Fail(extract_scripted_net_error(heap, types, err_ty, &err_val))
                }
                2 => {
                    let count = heap
                        .extract_case_field(types, reply_ty, reply_val, 2, 0)
                        .as_int();
                    ScriptedReply::TruncateAfter(count)
                }
                _ => {
                    return Err(HostError::Internal {
                        reason: "invalid Network.ScriptedReply tag",
                    });
                }
            };
            replies.push(item);
        }
        scripts.push(ScriptEntry {
            method,
            url_prefix,
            replies,
            cursor: 0,
        });
    }
    let state = Rc::new(RefCell::new(FakeScriptedState {
        scripts,
        recorded: Vec::new(),
    }));
    Ok(heap.alloc_capability(
        Capability::Network,
        result_ty,
        Rc::new(NetworkCap::FakeScripted {
            state,
            allowed: None,
        }),
    )?)
}

fn chunked_request_len(mut body: &[u8]) -> Option<usize> {
    let total = body.len();
    loop {
        let end = body.windows(2).position(|w| w == b"\r\n")?;
        let line = std::str::from_utf8(&body[..end]).ok()?;
        let size = line.split(';').next()?.trim_end();
        let size = usize::from_str_radix(size, 16).ok()?;
        body = &body[end + 2..];
        if size == 0 {
            let trailers_len = if body.starts_with(b"\r\n") {
                2
            } else {
                body.windows(4).position(|w| w == b"\r\n\r\n")? + 4
            };
            return Some(total - body.len() + trailers_len);
        }
        body = body.get(size..)?.strip_prefix(b"\r\n")?;
    }
}

fn scripted_request_len(sent: &[u8]) -> Option<usize> {
    let head_end = sent.windows(4).position(|w| w == b"\r\n\r\n")?;
    let body_start = head_end + 4;
    let head = String::from_utf8_lossy(&sent[..head_end]);
    let mut headers = head
        .split("\r\n")
        .skip(1)
        .filter_map(|line| line.split_once(':'));
    let body = &sent[body_start..];
    let body_len = if headers.clone().any(|(name, value)| {
        name.eq_ignore_ascii_case("transfer-encoding")
            && value
                .split(',')
                .any(|coding| coding.trim().eq_ignore_ascii_case("chunked"))
    }) {
        chunked_request_len(body)?
    } else {
        match headers.find(|(name, _)| name.eq_ignore_ascii_case("content-length")) {
            Some((_, value)) => value.trim().parse::<usize>().ok()?,
            None => 0,
        }
    };
    (body_len <= body.len()).then(|| body_start + body_len)
}

fn resolve_scripted_reply(
    _heap: &Heap,
    scripted: &mut ScriptedConnection,
    request_len: usize,
) -> Result<(), HostError> {
    let (entry, path) = parse_sent_http_request(
        &scripted.sent[..request_len],
        scripted.secure,
        &scripted.host,
        scripted.port,
    );
    scripted.sent = Vec::new();
    let mut state = scripted.state.borrow_mut();
    let matched_idx = state.scripts.iter().position(|script| {
        (script.method == "*" || script.method.eq_ignore_ascii_case(&entry.method))
            && scripted_url_matches(&entry.url, &path, &script.url_prefix)
    });
    push_recorded_call(&mut state.recorded, entry);
    let Some(sidx) = matched_idx else {
        scripted.active = ActiveScriptedReply::Refused;
        return Ok(());
    };
    if state.scripts[sidx].replies.is_empty() {
        scripted.active = ActiveScriptedReply::Refused;
        return Ok(());
    }
    let ridx = state.scripts[sidx]
        .cursor
        .min(state.scripts[sidx].replies.len() - 1);
    if state.scripts[sidx].cursor + 1 < state.scripts[sidx].replies.len() {
        state.scripts[sidx].cursor += 1;
    }
    match &state.scripts[sidx].replies[ridx] {
        ScriptedReply::Fail(err) => scripted.active = ActiveScriptedReply::Failed(err.clone()),
        ScriptedReply::Respond(wire) => {
            scripted.active = ActiveScriptedReply::Bytes {
                wire: wire.clone(),
                pos: 0,
                fill_left: 0,
            }
        }
        ScriptedReply::TruncateAfter(n) => {
            let fill_left = (*n).max(0) as u64;
            let declared_len = fill_left + 64;
            let wire = format!("HTTP/1.1 200 OK\r\nContent-Length: {declared_len}\r\n\r\n");
            scripted.active = ActiveScriptedReply::Bytes {
                wire: wire.into_bytes(),
                pos: 0,
                fill_left,
            };
        }
    }
    Ok(())
}

fn push_recorded_call(recorded: &mut Vec<RecordedCallEntry>, entry: RecordedCallEntry) {
    if recorded.len() < MO_LIMIT_RECORDED_CALLS as usize {
        recorded.push(entry);
    }
}

fn scripted_url_matches(entry_url: &str, entry_path: &str, url_prefix: &str) -> bool {
    if url_prefix.is_empty() {
        return false;
    }
    if url_prefix.starts_with('/') {
        if !entry_path.starts_with(url_prefix) {
            return false;
        }
        let rest = &entry_path[url_prefix.len()..];
        return url_prefix == "/"
            || url_prefix.ends_with('/')
            || rest.is_empty()
            || matches!(rest.as_bytes()[0], b'/' | b'?' | b'#');
    }
    if !entry_url.starts_with(url_prefix) {
        return false;
    }
    let rest = &entry_url[url_prefix.len()..];
    url_prefix.ends_with('/') || rest.is_empty() || matches!(rest.as_bytes()[0], b'/' | b'?' | b'#')
}

pub(crate) fn network_is_fake_val(v: &Value) -> bool {
    matches!(
        v.as_capability().inner.downcast_ref::<NetworkCap>(),
        Some(NetworkCap::Fake { .. } | NetworkCap::FakeScripted { .. })
    )
}

pub(crate) fn chaos_net_fake(args: &[Value], op: HostOpId) -> bool {
    match op {
        HostOpId::NetworkConnect | HostOpId::NetworkConnectSecure => network_is_fake_val(&args[0]),
        HostOpId::ConnectionSend | HostOpId::ConnectionReceive => matches!(
            args[0]
                .as_capability()
                .inner
                .downcast_ref::<ConnectionCap>(),
            Some(ConnectionCap::Fake(_) | ConnectionCap::Scripted(_))
        ),
        _ => false,
    }
}

pub(crate) fn chaos_net_error(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    op: HostOpId,
) -> Result<Value, HostError> {
    let err = match op {
        HostOpId::NetworkConnect | HostOpId::NetworkConnectSecure => NetErr::TimedOut,
        _ => NetErr::Closed,
    };
    make_network_error(heap, types, result_ty, err, &Value::Unit, 0)
}

pub(crate) fn connect_unix(
    host: &mut crate::HostContext,
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, HostError> {
    #[cfg(target_os = "linux")]
    {
        use rustix::io::Errno;
        use rustix::net::{
            AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with, sockopt,
        };
        let cap = crate::downcast_cap::<NetworkCap>(&args[0], "Network capability");
        let folder = crate::downcast_cap::<crate::FolderCap>(&args[1], "Files capability");
        if u64::from(host.open_connections.get()) >= MO_LIMIT_OPEN_CONNECTIONS
            && let NetworkCap::Real { pool, registry, .. } = cap
        {
            let _ = registry.evict_one_for_pressure(pool);
        }
        if u64::from(host.open_connections.get()) >= MO_LIMIT_OPEN_CONNECTIONS {
            return Err(HostError::Bug {
                reason: "too many connections open at once",
                detail: None,
            });
        }
        let reservation = crate::HandleReservation::acquire(
            &host.open_connections,
            MO_LIMIT_OPEN_CONNECTIONS,
            "too many connections open at once",
        )?;
        let opened = (|| {
            let NetworkCap::Real { allowed: None, .. } = cap else {
                return Err(NetErr::Refused);
            };
            let crate::FolderCap::Real(folder) = folder else {
                return Err(NetErr::Refused);
            };
            let within = u64::try_from(args[3].as_duration()).unwrap_or_default();
            if within == 0 {
                return Err(NetErr::TimedOut);
            }
            let timeout = Duration::from_micros(within);
            let started = Instant::now();
            let deadline = saturating_deadline(timeout);
            let inode =
                crate::real_files::confined_socket(&mut host.resolver, folder, args[2].as_text())
                    .map_err(|_| NetErr::Refused)?;
            use std::os::fd::AsRawFd;
            let address = SocketAddrUnix::new(format!("/proc/self/fd/{}", inode.as_raw_fd()))
                .map_err(|_| NetErr::Refused)?;
            let fd = socket_with(
                AddressFamily::UNIX,
                SocketType::STREAM,
                SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
                None,
            )
            .map_err(|error| NetErr::Broken(error.to_string()))?;
            match connect(&fd, &address) {
                Ok(()) => {}
                Err(Errno::INPROGRESS | Errno::INTR) => {
                    wait_fd_interruptible(
                        fd.as_fd(),
                        rustix::event::PollFlags::OUT,
                        deadline,
                        host.task_cancel.as_deref(),
                    )?;
                    sockopt::socket_error(&fd)
                        .and_then(|result| result)
                        .map_err(|_| NetErr::Refused)?;
                }
                Err(Errno::CONNREFUSED | Errno::NOENT | Errno::ACCESS) => {
                    return Err(NetErr::Refused);
                }
                Err(Errno::AGAIN) => return Err(NetErr::TimedOut),
                Err(error) => return Err(NetErr::Broken(error.to_string())),
            }
            Ok((
                std::os::unix::net::UnixStream::from(fd),
                started,
                timeout,
                deadline,
            ))
        })();
        let (stream, started, idle_timeout, deadline) = match opened {
            Ok(connection) => connection,
            Err(error) => return make_network_error(heap, types, result_ty, error, &args[2], 0),
        };
        let conn = RealConnection {
            socket: Some(SocketLease {
                transport: RealTransport::Unix(stream),
                open_connections: reservation.retain(),
            }),
            started,
            idle_timeout,
            total_deadline: Some(deadline),
            return_to: None,
            websocket: ClientFrames::new(),
        };
        let ok = find_case_tag(types, result_ty, "Ok");
        let conn_ty = types.get(result_ty).cases[ok as usize].fields[0].ty;
        let conn = heap.alloc_capability(
            Capability::Connection,
            conn_ty,
            Rc::new(ConnectionCap::Real(RefCell::new(conn))),
        )?;
        make_network_ok(heap, types, result_ty, conn)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = host;
        make_network_error(heap, types, result_ty, NetErr::Refused, &args[2], 0)
    }
}

pub(crate) fn call_network(
    heap: &Heap,
    types: &TypeTable,
    open_connections: &std::sync::Arc<crate::HandleCounter>,
    op: HostOpId,
    result_ty: u32,
    args: &[Value],
    cancel: Option<&AtomicBool>,
) -> Result<Value, HostError> {
    match op {
        HostOpId::NetworkRecordedCalls => {
            let net = crate::downcast_cap::<NetworkCap>(&args[0], "Network capability");
            let entries = match net {
                NetworkCap::Real { .. } => {
                    return Err(HostError::Bug {
                        reason: "network observation needs a fake",
                        detail: None,
                    });
                }
                NetworkCap::Fake { recorded, .. } => recorded.borrow().clone(),
                NetworkCap::FakeScripted { state, .. } => state.borrow().recorded.clone(),
            };
            let rec_ty = types.get(result_ty).parameters[0];
            let rec_layout = types
                .find_record_layout(rec_ty)
                .ok_or(HostError::Internal {
                    reason: "missing record layout for Network.RecordedCall",
                })?;
            let headers_list_ty = types.get(rec_ty).fields[2].ty;
            let pair_tup_ty = types.get(headers_list_ty).parameters[0];
            let pair_tup_layout =
                types
                    .find_tuple_layout(pair_tup_ty)
                    .ok_or(HostError::Internal {
                        reason: "missing tuple layout for Network.RecordedCall header",
                    })?;

            let mut out = VecDeque::with_capacity(entries.len());
            for entry in entries {
                let mut hdr_items = VecDeque::with_capacity(entry.headers.len());
                for (k, v) in entry.headers {
                    let kv = heap.alloc_text(k)?;
                    let vv = heap.alloc_text(v)?;
                    hdr_items.push_back(heap.construct(types, pair_tup_layout, vec![kv, vv])?);
                }
                let hdrs_val = heap.alloc_list(hdr_items)?;
                let method = heap.alloc_text(entry.method)?;
                let url = heap.alloc_text(entry.url)?;
                let body = heap.alloc_bytes(entry.body)?;
                let rec = heap.construct(types, rec_layout, vec![method, url, hdrs_val, body])?;
                out.push_back(rec);
            }
            Ok(heap.alloc_list(out)?)
        }

        HostOpId::NetworkAllowHosts => {
            let net = crate::downcast_cap::<NetworkCap>(&args[0], "Network capability");
            let existing = match net {
                NetworkCap::Real { allowed, .. }
                | NetworkCap::Fake { allowed, .. }
                | NetworkCap::FakeScripted { allowed, .. } => allowed,
            };
            let mut next_rules = Vec::new();
            for item in args[1].as_list().iter() {
                let Some(req) = parse_target(item.as_text()) else {
                    continue;
                };
                match existing {
                    None => push_unique_rule(&mut next_rules, req),
                    Some(prev) => {
                        for old in prev {
                            if old.host != req.host {
                                continue;
                            }
                            if old.port != 0 && req.port != 0 && old.port != req.port {
                                continue;
                            }
                            let narrowed = TargetRule {
                                host: req.host.clone(),
                                port: if old.port != 0 { old.port } else { req.port },
                            };
                            push_unique_rule(&mut next_rules, narrowed);
                        }
                    }
                }
            }
            let new_cap = match net {
                NetworkCap::Real { registry, .. } => NetworkCap::Real {
                    allowed: Some(next_rules),
                    pool: registry.new_pool(),
                    registry: Arc::clone(registry),
                },
                NetworkCap::Fake {
                    peers, recorded, ..
                } => NetworkCap::Fake {
                    peers: Rc::clone(peers),
                    recorded: Rc::clone(recorded),
                    allowed: Some(next_rules),
                },
                NetworkCap::FakeScripted { state, .. } => NetworkCap::FakeScripted {
                    state: Rc::clone(state),
                    allowed: Some(next_rules),
                },
            };
            Ok(heap.alloc_capability(Capability::Network, result_ty, Rc::new(new_cap))?)
        }

        HostOpId::NetworkConnect | HostOpId::NetworkConnectSecure => {
            let secure = op == HostOpId::NetworkConnectSecure;
            let net = crate::downcast_cap::<NetworkCap>(&args[0], "Network capability");
            let host_str = args[1].as_text();
            let port = args[2].as_int();
            if !(1..=65535).contains(&port) {
                return Err(HostError::Bug {
                    reason: "port outside 1 to 65535",
                    detail: None,
                });
            }
            let port_u16 = port as u16;
            let allowed = match net {
                NetworkCap::Real { allowed, .. }
                | NetworkCap::Fake { allowed, .. }
                | NetworkCap::FakeScripted { allowed, .. } => allowed,
            };
            if !is_host_allowed(allowed, host_str, port_u16) {
                return make_network_error(heap, types, result_ty, NetErr::Refused, &args[1], port);
            }

            let ok_tag = find_case_tag(types, result_ty, "Ok");
            let conn_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;

            match net {
                NetworkCap::Fake {
                    peers, recorded, ..
                } => {
                    if !host_named(host_str.as_bytes()) {
                        return make_network_error(
                            heap,
                            types,
                            result_ty,
                            NetErr::UnknownHost,
                            &args[1],
                            port,
                        );
                    }
                    let key_str = format!("{host_str}:{port_u16}");
                    let Some(replies) = peers.get(&key_str).cloned() else {
                        return make_network_error(
                            heap,
                            types,
                            result_ty,
                            NetErr::UnknownHost,
                            &args[1],
                            port,
                        );
                    };
                    let conn_cap = ConnectionCap::Fake(RefCell::new(FakeConnection {
                        replies,
                        recorded: Rc::clone(recorded),
                        secure,
                        host: host_str.to_string(),
                        port: port_u16,
                        recorded_yet: false,
                        sent: Vec::new(),
                        position: -1,
                        websocket: ClientFrames::new(),
                    }));
                    let val =
                        heap.alloc_capability(Capability::Connection, conn_ty, Rc::new(conn_cap))?;
                    make_network_ok(heap, types, result_ty, val)
                }
                NetworkCap::FakeScripted { state, .. } => {
                    if !host_named(host_str.as_bytes()) {
                        return make_network_error(
                            heap,
                            types,
                            result_ty,
                            NetErr::UnknownHost,
                            &args[1],
                            port,
                        );
                    }
                    let conn_cap = ConnectionCap::Scripted(RefCell::new(ScriptedConnection {
                        state: Rc::clone(state),
                        secure,
                        host: host_str.to_string(),
                        port: port_u16,
                        sent: Vec::new(),
                        active: ActiveScriptedReply::Pending,
                        websocket: ClientFrames::new(),
                    }));
                    let val =
                        heap.alloc_capability(Capability::Connection, conn_ty, Rc::new(conn_cap))?;
                    make_network_ok(heap, types, result_ty, val)
                }
                NetworkCap::Real { pool, registry, .. } => {
                    if !host_named(host_str.as_bytes()) {
                        return make_network_error(
                            heap,
                            types,
                            result_ty,
                            NetErr::UnknownHost,
                            &args[1],
                            port,
                        );
                    }
                    let within_us = args[3].as_duration();
                    if within_us <= 0 {
                        return make_network_error(
                            heap,
                            types,
                            result_ty,
                            NetErr::TimedOut,
                            &args[1],
                            port,
                        );
                    }
                    let now = Instant::now();
                    let dur = Duration::from_micros(within_us as u64);
                    let deadline = saturating_deadline(dur);

                    let peer = Peer {
                        host: host_str.to_ascii_lowercase(),
                        port: port_u16,
                        secure,
                    };
                    let reused = pool
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take(&peer);
                    let socket = if let Some(socket) = reused {
                        socket
                    } else {
                        if u64::from(open_connections.get()) >= MO_LIMIT_OPEN_CONNECTIONS {
                            let _ = registry.evict_one_for_pressure(pool);
                        }
                        if u64::from(open_connections.get()) >= MO_LIMIT_OPEN_CONNECTIONS {
                            return Err(HostError::Bug {
                                reason: "too many connections open at once",
                                detail: None,
                            });
                        }
                        let reservation = crate::HandleReservation::acquire(
                            open_connections,
                            MO_LIMIT_OPEN_CONNECTIONS,
                            "too many connections open at once",
                        )?;
                        let opened = (|| {
                            let addresses =
                                resolve_host_with_deadline(host_str, port_u16, deadline, cancel)?;
                            let addresses =
                                filter_allowed_addresses(host_str, port_u16, addresses, allowed)?;
                            #[cfg(unix)]
                            let stream = match cancel {
                                Some(cancel) => {
                                    open_tcp_interruptible(&addresses, deadline, cancel)?
                                }
                                None => open_tcp_socket(&addresses, deadline)?,
                            };
                            #[cfg(not(unix))]
                            let stream = open_tcp_socket(&addresses, deadline)?;
                            if secure {
                                tls_handshake(stream, host_str, deadline, cancel)
                                    .map(|tls| RealTransport::Tls(Box::new(tls)))
                            } else {
                                Ok(RealTransport::Plain(stream))
                            }
                        })();
                        let transport = match opened {
                            Ok(transport) => transport,
                            Err(error) => {
                                return make_network_error(
                                    heap, types, result_ty, error, &args[1], port,
                                );
                            }
                        };
                        SocketLease {
                            transport,
                            open_connections: reservation.retain(),
                        }
                    };
                    let real_conn = RealConnection {
                        socket: Some(socket),
                        started: now,
                        idle_timeout: dur,
                        total_deadline: Some(deadline),
                        return_to: Some((Arc::clone(pool), peer)),
                        websocket: ClientFrames::new(),
                    };
                    let conn_cap = ConnectionCap::Real(RefCell::new(real_conn));
                    let val =
                        heap.alloc_capability(Capability::Connection, conn_ty, Rc::new(conn_cap))?;
                    make_network_ok(heap, types, result_ty, val)
                }
            }
        }

        HostOpId::ConnectionWsHandshakeKey => {
            let connection =
                crate::downcast_cap::<ConnectionCap>(&args[0], "Connection capability");
            let mut nonce = *b"the sample nonce";
            if matches!(connection, ConnectionCap::Real(_)) {
                getrandom::fill(&mut nonce).map_err(websocket_entropy_failed)?;
            }
            client_frames(connection).start();
            let key = websocket::encode_base64(&nonce);
            let expected = websocket::expected_accept(&key);
            let layout = types
                .find_record_layout(result_ty)
                .ok_or(HostError::Internal {
                    reason: "internal error: WebSocket handshake record layout",
                })?;
            let fields = vec![heap.alloc_text(key)?, heap.alloc_text(expected)?];
            Ok(heap.construct(types, layout, fields)?)
        }
        HostOpId::ConnectionWsEncodeFrame => {
            let connection =
                crate::downcast_cap::<ConnectionCap>(&args[0], "Connection capability");
            let (tag, payload_val) = match &args[1] {
                Value::ChoiceRef { tag, payload } => (*tag, Value::Ref(payload.clone())),
                _ => {
                    return Err(HostError::Internal {
                        reason: "internal error: WebSocket frame must be ChoiceRef",
                    });
                }
            };
            let payload = payload_val.as_bytes();
            let opcode: Option<u8> = match tag {
                0 => Some(1),
                1 => Some(2),
                2 => Some(9),
                3 => Some(10),
                4 => Some(8),
                _ => None,
            };
            let err_invalid = || -> Result<Value, HostError> {
                let err_ty = types.get(result_ty).cases[1].fields[0].ty;
                let err_val = heap.make_case(types, err_ty, 0, Vec::new())?;
                Ok(heap.make_result(types, result_ty, Err(err_val))?)
            };
            let Some(opcode) = opcode else {
                return err_invalid();
            };
            if payload.len() > websocket::MAX_MESSAGE || (opcode >= 8 && payload.len() > 125) {
                return err_invalid();
            }
            let mut key = client_frames(connection).next_fake_mask();
            if matches!(connection, ConnectionCap::Real(_)) {
                getrandom::fill(&mut key).map_err(websocket_entropy_failed)?;
            }
            let bytes = heap.alloc_bytes(websocket::masked_frame(opcode, payload, key))?;
            Ok(heap.make_result(types, result_ty, Ok(bytes))?)
        }
        HostOpId::ConnectionWsDecodeFrame => {
            let connection =
                crate::downcast_cap::<ConnectionCap>(&args[0], "Connection capability");
            let event = client_frames(connection).step(args[1].as_bytes());
            let Some((code, payload)) = event else {
                return Ok(heap.make_option(types, result_ty, None)?);
            };
            let frame_ty = types.get(result_ty).cases[1].fields[0].ty;
            let tag = match code {
                1 => 0,
                2 => 1,
                9 => 2,
                10 => 3,
                8 => 4,
                _ => 5,
            };
            let bytes = heap.alloc_bytes(payload)?;
            let frame = heap.make_case(types, frame_ty, tag, vec![bytes])?;
            Ok(heap.make_option(types, result_ty, Some(frame))?)
        }

        HostOpId::ConnectionRecycle => {
            let conn = crate::downcast_cap::<ConnectionCap>(&args[0], "Connection capability");
            if let ConnectionCap::Real(conn) = conn {
                conn.borrow_mut().recycle();
            }
            Ok(Value::Unit)
        }

        HostOpId::ConnectionSetTimeouts => {
            let conn = crate::downcast_cap::<ConnectionCap>(&args[0], "Connection capability");
            let Ok(idle) = u64::try_from(args[1].as_duration()) else {
                return make_network_error(
                    heap,
                    types,
                    result_ty,
                    NetErr::TimedOut,
                    &Value::Unit,
                    0,
                );
            };
            let total = if let Value::ChoiceInline { tag: choice, bits } = args[2]
                && let mo_heap::InlinePayload::Duration(micros) = choice.payload(bits)
            {
                let Ok(total) = u64::try_from(micros) else {
                    return make_network_error(
                        heap,
                        types,
                        result_ty,
                        NetErr::TimedOut,
                        &Value::Unit,
                        0,
                    );
                };
                Some(Duration::from_micros(total))
            } else {
                None
            };
            if idle == 0 || total.is_some_and(|limit| limit.is_zero()) {
                return make_network_error(
                    heap,
                    types,
                    result_ty,
                    NetErr::TimedOut,
                    &Value::Unit,
                    0,
                );
            }
            if let ConnectionCap::Real(conn) = conn {
                let mut conn = conn.borrow_mut();
                conn.idle_timeout = Duration::from_micros(idle);
                conn.total_deadline = total.map(|limit| {
                    conn.started
                        .checked_add(limit)
                        .unwrap_or_else(|| saturating_deadline(limit))
                });
            }
            make_network_ok(heap, types, result_ty, Value::Unit)
        }

        HostOpId::ConnectionSend => {
            let conn_cap = crate::downcast_cap::<ConnectionCap>(&args[0], "Connection capability");
            let bytes = args[1].as_bytes();
            match conn_cap {
                ConnectionCap::Fake(cell) => {
                    let mut fake = cell.borrow_mut();
                    if fake.position >= 0 {
                        if fake.websocket.started() {
                            return make_network_ok(heap, types, result_ty, Value::Unit);
                        }
                        return make_network_error(
                            heap,
                            types,
                            result_ty,
                            NetErr::Closed,
                            &Value::Unit,
                            0,
                        );
                    }
                    if !bytes.is_empty() {
                        let new_len = fake.sent.len().saturating_add(bytes.len());
                        if new_len as u64 > mo_def::limits::MO_LIMIT_VALUE_BYTES {
                            return Err(HostError::OutOfMemory {
                                value_bytes_limit: true,
                            });
                        }
                        let mut scratch = ScratchGuard::new(heap.budget());
                        scratch.charge(new_len)?;
                        fake.sent.extend_from_slice(bytes);
                    }
                    make_network_ok(heap, types, result_ty, Value::Unit)
                }
                ConnectionCap::Scripted(cell) => {
                    let mut scripted = cell.borrow_mut();
                    if !matches!(scripted.active, ActiveScriptedReply::Pending) {
                        if scripted.websocket.started() {
                            return make_network_ok(heap, types, result_ty, Value::Unit);
                        }
                        return make_network_error(
                            heap,
                            types,
                            result_ty,
                            NetErr::Closed,
                            &Value::Unit,
                            0,
                        );
                    }
                    if !bytes.is_empty() {
                        let new_len = scripted.sent.len().saturating_add(bytes.len());
                        if new_len as u64 > mo_def::limits::MO_LIMIT_VALUE_BYTES {
                            return Err(HostError::OutOfMemory {
                                value_bytes_limit: true,
                            });
                        }
                        let mut scratch = ScratchGuard::new(heap.budget());
                        scratch.charge(new_len)?;
                        scripted.sent.extend_from_slice(bytes);
                        drop(scratch);
                        if let Some(request_len) = scripted_request_len(&scripted.sent) {
                            resolve_scripted_reply(heap, &mut scripted, request_len)?;
                        }
                    }
                    make_network_ok(heap, types, result_ty, Value::Unit)
                }
                ConnectionCap::Real(cell) => {
                    let mut real = cell.borrow_mut();
                    match real_send_all(&mut real, bytes, cancel) {
                        Ok(()) => make_network_ok(heap, types, result_ty, Value::Unit),
                        Err(err) => {
                            make_network_error(heap, types, result_ty, err, &Value::Unit, 0)
                        }
                    }
                }
            }
        }

        HostOpId::ConnectionReceive => {
            let most = args[1].as_int();
            if most < 1 || (most as u64) > MO_LIMIT_RECEIVE_BYTES {
                return Err(HostError::Bug {
                    reason: "most below 1 or above the receive limit",
                    detail: None,
                });
            }
            let most_usize = most as usize;
            let conn_cap = crate::downcast_cap::<ConnectionCap>(&args[0], "Connection capability");
            match conn_cap {
                ConnectionCap::Fake(cell) => {
                    let mut fake = cell.borrow_mut();
                    if !fake.recorded_yet {
                        fake.recorded_yet = true;
                        let (entry, _) =
                            parse_sent_http_request(&fake.sent, fake.secure, &fake.host, fake.port);
                        push_recorded_call(&mut fake.recorded.borrow_mut(), entry);
                    }
                    let pos = if fake.position < 0 { 0 } else { fake.position };
                    let found = fake
                        .replies
                        .iter()
                        .find(|(req, _)| req.as_slice() == fake.sent.as_slice())
                        .map(|(_, resp)| resp.as_slice());
                    if let Some(reply_bytes) = found {
                        let pos_u = pos as usize;
                        let left = reply_bytes.len().saturating_sub(pos_u).min(most_usize);
                        let chunk = reply_bytes[pos_u..pos_u + left].to_vec();
                        let val = heap.alloc_bytes(chunk)?;
                        let res = make_network_ok(heap, types, result_ty, val)?;
                        fake.position = pos + left as i64;
                        Ok(res)
                    } else {
                        let reason = describe_fake_mismatch(&fake.replies, &fake.sent);
                        let res = make_network_error(
                            heap,
                            types,
                            result_ty,
                            NetErr::Broken(reason),
                            &Value::Unit,
                            0,
                        )?;
                        fake.position = pos;
                        Ok(res)
                    }
                }
                ConnectionCap::Scripted(cell) => {
                    let mut scripted = cell.borrow_mut();
                    let chunk = match &mut scripted.active {
                        ActiveScriptedReply::Bytes {
                            wire,
                            pos,
                            fill_left,
                        } => {
                            let take = (wire.len() - *pos).min(most_usize);
                            let fill = (*fill_left).min((most_usize - take) as u64) as usize;
                            let mut chunk = Vec::with_capacity(take + fill);
                            chunk.extend_from_slice(&wire[*pos..*pos + take]);
                            chunk.resize(take + fill, b'x');
                            *pos += take;
                            *fill_left -= fill as u64;
                            chunk
                        }
                        ActiveScriptedReply::Failed(err) => {
                            let err = err.clone();
                            scripted.active = ActiveScriptedReply::Closed;
                            return match err {
                                ScriptedNetErr::UnknownHost(host) => {
                                    let host_val = heap.alloc_text(host)?;
                                    make_network_error(
                                        heap,
                                        types,
                                        result_ty,
                                        NetErr::UnknownHost,
                                        &host_val,
                                        0,
                                    )
                                }
                                ScriptedNetErr::Refused(host, port) => {
                                    let host_val = heap.alloc_text(host)?;
                                    make_network_error(
                                        heap,
                                        types,
                                        result_ty,
                                        NetErr::Refused,
                                        &host_val,
                                        port,
                                    )
                                }
                                ScriptedNetErr::TimedOut => make_network_error(
                                    heap,
                                    types,
                                    result_ty,
                                    NetErr::TimedOut,
                                    &Value::Unit,
                                    0,
                                ),
                                ScriptedNetErr::Closed => make_network_error(
                                    heap,
                                    types,
                                    result_ty,
                                    NetErr::Closed,
                                    &Value::Unit,
                                    0,
                                ),
                                ScriptedNetErr::Broken(reason) => make_network_error(
                                    heap,
                                    types,
                                    result_ty,
                                    NetErr::Broken(reason),
                                    &Value::Unit,
                                    0,
                                ),
                                ScriptedNetErr::Certificate(reason) => make_network_error(
                                    heap,
                                    types,
                                    result_ty,
                                    NetErr::Certificate(reason),
                                    &Value::Unit,
                                    0,
                                ),
                            };
                        }
                        ActiveScriptedReply::Refused => {
                            scripted.active = ActiveScriptedReply::Closed;
                            let host_val = heap.alloc_text(scripted.host.clone())?;
                            let port = i64::from(scripted.port);
                            return make_network_error(
                                heap,
                                types,
                                result_ty,
                                NetErr::Refused,
                                &host_val,
                                port,
                            );
                        }
                        ActiveScriptedReply::Closed => Vec::new(),
                        ActiveScriptedReply::Pending => {
                            return make_network_error(
                                heap,
                                types,
                                result_ty,
                                NetErr::TimedOut,
                                &Value::Unit,
                                0,
                            );
                        }
                    };
                    let val = heap.alloc_bytes(chunk)?;
                    make_network_ok(heap, types, result_ty, val)
                }
                ConnectionCap::Real(cell) => {
                    let mut scratch = ScratchGuard::new(heap.budget());
                    scratch.charge(most_usize)?;
                    let mut buf = vec![0u8; most_usize];
                    let mut real = cell.borrow_mut();
                    match real_receive_some(&mut real, &mut buf, cancel) {
                        Ok(n) => {
                            buf.truncate(n);
                            drop(scratch);
                            let val = heap.alloc_bytes(buf)?;
                            make_network_ok(heap, types, result_ty, val)
                        }
                        Err(err) => {
                            drop(scratch);
                            make_network_error(heap, types, result_ty, err, &Value::Unit, 0)
                        }
                    }
                }
            }
        }

        _ => unreachable!("non-network hostop routed to network module"),
    }
}

pub(crate) struct AsyncNetConnect {
    host: String,
    port: u16,
    secure: bool,
    allowed: Option<Vec<TargetRule>>,
    started: Instant,
    idle_timeout: Duration,
    deadline: Instant,
    peer: Peer,
    open_connections: std::sync::Arc<crate::HandleCounter>,
    cancel: std::sync::Arc<AtomicBool>,
}

pub(crate) struct AsyncNetConnectOutput {
    started: Instant,
    idle_timeout: Duration,
    deadline: Instant,
    peer: Peer,
    result: Result<SocketLease, NetErr>,
}

impl AsyncNetConnect {
    pub(crate) fn run(self) -> AsyncNetConnectOutput {
        let cancel = Some(self.cancel.as_ref());
        let result = (|| -> Result<SocketLease, NetErr> {
            let reservation = crate::HandleReservation::acquire(
                &self.open_connections,
                MO_LIMIT_OPEN_CONNECTIONS,
                "too many connections open at once",
            )
            .map_err(|_| NetErr::Broken("too many connections open at once".to_string()))?;
            let addresses =
                resolve_host_with_deadline(&self.host, self.port, self.deadline, cancel)?;
            let addresses =
                filter_allowed_addresses(&self.host, self.port, addresses, &self.allowed)?;
            #[cfg(unix)]
            let stream = open_tcp_interruptible(&addresses, self.deadline, self.cancel.as_ref())?;
            #[cfg(not(unix))]
            let stream = open_tcp_socket(&addresses, self.deadline)?;
            let transport = if self.secure {
                tls_handshake(stream, &self.host, self.deadline, cancel)
                    .map(|tls| RealTransport::Tls(Box::new(tls)))?
            } else {
                RealTransport::Plain(stream)
            };
            Ok(SocketLease {
                transport,
                open_connections: reservation.retain(),
            })
        })();
        AsyncNetConnectOutput {
            started: self.started,
            idle_timeout: self.idle_timeout,
            deadline: self.deadline,
            peer: self.peer,
            result,
        }
    }

    #[cfg(unix)]
    pub(crate) fn is_ip_literal(&self) -> bool {
        self.host.parse::<std::net::IpAddr>().is_ok()
    }

    #[cfg(unix)]
    pub(crate) fn submit_ip_to_reactor(
        self,
        reactor: &SocketReactor,
        on_done: Box<dyn FnOnce(AsyncNetConnectOutput) + Send + 'static>,
    ) {
        let Ok(ip) = self.host.parse::<std::net::IpAddr>() else {
            on_done(self.into_err_output(NetErr::UnknownHost));
            return;
        };
        let addrs = match filter_allowed_addresses(
            &self.host,
            self.port,
            vec![SocketAddr::new(ip, self.port)],
            &self.allowed,
        ) {
            Ok(addrs) => addrs,
            Err(err) => {
                on_done(self.into_err_output(err));
                return;
            }
        };
        self.submit_resolved(&reactor.control(), addrs, on_done);
    }

    #[cfg(unix)]
    pub(crate) fn resolve_dns_and_submit(
        self,
        control: &Arc<ReactorControl>,
        on_done: Box<dyn FnOnce(AsyncNetConnectOutput) + Send + 'static>,
    ) {
        let addresses = match resolve_host_with_deadline(
            &self.host,
            self.port,
            self.deadline,
            Some(self.cancel.as_ref()),
        ) {
            Ok(addrs) => addrs,
            Err(err) => {
                on_done(self.into_err_output(err));
                return;
            }
        };
        let addrs = match filter_allowed_addresses(&self.host, self.port, addresses, &self.allowed)
        {
            Ok(addrs) => addrs,
            Err(err) => {
                on_done(self.into_err_output(err));
                return;
            }
        };
        self.submit_resolved(control, addrs, on_done);
    }

    #[cfg(unix)]
    fn into_err_output(self, err: NetErr) -> AsyncNetConnectOutput {
        AsyncNetConnectOutput {
            started: self.started,
            idle_timeout: self.idle_timeout,
            deadline: self.deadline,
            peer: self.peer,
            result: Err(err),
        }
    }

    #[cfg(unix)]
    fn submit_resolved(
        self,
        control: &Arc<ReactorControl>,
        addrs: Vec<SocketAddr>,
        on_done: Box<dyn FnOnce(AsyncNetConnectOutput) + Send + 'static>,
    ) {
        let root_store = if self.secure {
            match load_root_store() {
                Ok(store) => Some(store),
                Err(err) => {
                    on_done(self.into_err_output(err));
                    return;
                }
            }
        } else {
            None
        };
        let guard = match NetConnGuard::acquire(&self.open_connections) {
            Ok(guard) => guard,
            Err(err) => {
                on_done(self.into_err_output(err));
                return;
            }
        };
        control.submit(Box::new(NetConnectOp {
            host: self.host,
            secure: self.secure,
            root_store,
            started: self.started,
            idle_timeout: self.idle_timeout,
            deadline: self.deadline,
            peer: self.peer,
            cancel: self.cancel,
            guard: Some(guard),
            phase: NetConnectPhase::Tcp {
                addrs,
                next_idx: 0,
                connecting: None,
                last_err: NetErr::Refused,
            },
            result: None,
            on_done: Some(on_done),
        }));
    }
}

#[cfg(unix)]
const NET_TLS_STEP_BUDGET: usize = 16;

#[cfg(unix)]
fn transport_raw_fd(transport: &RealTransport) -> RawFd {
    match transport {
        RealTransport::Plain(stream) => stream.as_raw_fd(),
        #[cfg(target_os = "linux")]
        RealTransport::Unix(stream) => stream.as_raw_fd(),
        RealTransport::Tls(tls) => tls.stream.as_raw_fd(),
    }
}

#[cfg(unix)]
fn open_nonblocking_socket(addr: &SocketAddr) -> Result<rustix::fd::OwnedFd, rustix::io::Errno> {
    use rustix::net::{AddressFamily, SocketFlags, SocketType, socket_with};
    let family = if addr.is_ipv4() {
        AddressFamily::INET
    } else {
        AddressFamily::INET6
    };
    #[cfg(target_vendor = "apple")]
    {
        socket_with(family, SocketType::STREAM, SocketFlags::empty(), None).and_then(|fd| {
            rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
            rustix::fs::fcntl_setfl(&fd, rustix::fs::OFlags::NONBLOCK)?;
            Ok(fd)
        })
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        socket_with(
            family,
            SocketType::STREAM,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )
    }
}

#[cfg(unix)]
struct NetConnGuard {
    open_connections: Arc<crate::HandleCounter>,
    active: bool,
}

#[cfg(unix)]
impl NetConnGuard {
    fn acquire(open_connections: &Arc<crate::HandleCounter>) -> Result<Self, NetErr> {
        open_connections
            .reserve(
                MO_LIMIT_OPEN_CONNECTIONS,
                "too many connections open at once",
            )
            .map_err(|_| NetErr::Broken("too many connections open at once".to_string()))?;
        Ok(Self {
            open_connections: Arc::clone(open_connections),
            active: true,
        })
    }

    fn into_lease(mut self, transport: RealTransport) -> SocketLease {
        self.active = false;
        SocketLease {
            transport,
            open_connections: Arc::clone(&self.open_connections),
        }
    }
}

#[cfg(unix)]
impl Drop for NetConnGuard {
    fn drop(&mut self) {
        if self.active {
            self.open_connections.release();
        }
    }
}

#[cfg(unix)]
enum NetConnectPhase {
    Tcp {
        addrs: Vec<SocketAddr>,
        next_idx: usize,
        connecting: Option<rustix::fd::OwnedFd>,
        last_err: NetErr,
    },
    Tls {
        tls: Box<RealTls>,
        is_ip: bool,
    },
    Done,
}

#[cfg(unix)]
struct NetConnectOp {
    host: String,
    secure: bool,
    root_store: Option<Arc<RootCertStore>>,
    started: Instant,
    idle_timeout: Duration,
    deadline: Instant,
    peer: Peer,
    cancel: Arc<AtomicBool>,
    guard: Option<NetConnGuard>,
    phase: NetConnectPhase,
    result: Option<Result<SocketLease, NetErr>>,
    on_done: Option<Box<dyn FnOnce(AsyncNetConnectOutput) + Send + 'static>>,
}

#[cfg(unix)]
impl NetConnectOp {
    fn abort_phase(&mut self, reg: &mut OpReg<'_>) {
        let prev = std::mem::replace(&mut self.phase, NetConnectPhase::Done);
        match prev {
            NetConnectPhase::Tcp {
                connecting: Some(fd),
                ..
            } => {
                reg.will_close_fd(fd.as_raw_fd());
                drop(fd);
            }
            NetConnectPhase::Tls { tls, .. } => {
                reg.will_close_fd(tls.stream.as_raw_fd());
                drop(tls);
            }
            NetConnectPhase::Tcp {
                connecting: None, ..
            }
            | NetConnectPhase::Done => {}
        }
    }

    fn finish_with_transport(&mut self, transport: RealTransport) -> StepStatus {
        self.phase = NetConnectPhase::Done;
        let Some(guard) = self.guard.take() else {
            self.result = Some(Err(NetErr::Closed));
            return StepStatus::Done;
        };
        self.result = Some(Ok(guard.into_lease(transport)));
        StepStatus::Done
    }

    fn enter_tls(&mut self, stream: TcpStream, reg: &mut OpReg<'_>) -> Result<(), NetErr> {
        let Some(root_store) = self.root_store.take() else {
            reg.will_close_fd(stream.as_raw_fd());
            drop(stream);
            return Err(NetErr::Certificate(
                "could not load root certificates".to_string(),
            ));
        };
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = match ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        {
            Ok(b) => b.with_root_certificates(root_store).with_no_client_auth(),
            Err(e) => {
                reg.will_close_fd(stream.as_raw_fd());
                drop(stream);
                return Err(NetErr::Broken(e.to_string()));
            }
        };
        let server_name = match ServerName::try_from(self.host.clone()) {
            Ok(sn) => sn,
            Err(_) => {
                reg.will_close_fd(stream.as_raw_fd());
                drop(stream);
                return Err(NetErr::Broken("TLS host setup failed".to_string()));
            }
        };
        let is_ip = matches!(server_name, ServerName::IpAddress(_));
        let mut conn = match ClientConnection::new(Arc::new(config), server_name) {
            Ok(c) => c,
            Err(e) => {
                reg.will_close_fd(stream.as_raw_fd());
                drop(stream);
                return Err(NetErr::Broken(e.to_string()));
            }
        };
        conn.set_buffer_limit(Some(OUTBOUND_TLS_BUF_LIMIT));
        self.phase = NetConnectPhase::Tls {
            tls: Box::new(RealTls { stream, conn }),
            is_ip,
        };
        Ok(())
    }
}

#[cfg(unix)]
impl ReactorOp for NetConnectOp {
    fn step(&mut self, reg: &mut OpReg<'_>, now: Instant) -> StepStatus {
        use mio::Interest;
        use rustix::io::Errno;
        use rustix::net::{connect, sockopt};

        loop {
            if self.cancel.load(Ordering::Acquire) {
                self.abort_phase(reg);
                self.result = Some(Err(NetErr::Closed));
                return StepStatus::Done;
            }
            if now >= self.deadline {
                self.abort_phase(reg);
                self.result = Some(Err(NetErr::TimedOut));
                return StepStatus::Done;
            }

            match &mut self.phase {
                NetConnectPhase::Tcp {
                    addrs,
                    next_idx,
                    connecting,
                    last_err,
                } => {
                    if let Some(fd) = connecting.take() {
                        match sockopt::socket_error(&fd) {
                            Ok(Ok(())) => {
                                let stream = TcpStream::from(fd);
                                if self.secure {
                                    if let Err(err) = self.enter_tls(stream, reg) {
                                        self.result = Some(Err(err));
                                        return StepStatus::Done;
                                    }
                                    continue;
                                }
                                return self.finish_with_transport(RealTransport::Plain(stream));
                            }
                            Ok(Err(Errno::INPROGRESS)) => {
                                let raw = fd.as_raw_fd();
                                *connecting = Some(fd);
                                return StepStatus::Pending {
                                    fd: raw,
                                    interest: Interest::WRITABLE,
                                    deadline: Some(self.deadline),
                                };
                            }
                            Ok(Err(Errno::CONNREFUSED)) => {
                                reg.will_close_fd(fd.as_raw_fd());
                                drop(fd);
                                *last_err = NetErr::Refused;
                            }
                            Ok(Err(err)) | Err(err) => {
                                reg.will_close_fd(fd.as_raw_fd());
                                drop(fd);
                                *last_err = NetErr::Broken(err.to_string());
                            }
                        }
                    }

                    let mut connected_stream = None;
                    while *next_idx < addrs.len() {
                        let address = addrs[*next_idx];
                        *next_idx += 1;
                        let fd = match open_nonblocking_socket(&address) {
                            Ok(fd) => fd,
                            Err(err) => {
                                *last_err = NetErr::Broken(err.to_string());
                                continue;
                            }
                        };
                        match connect(&fd, &address) {
                            Ok(()) => {
                                connected_stream = Some(TcpStream::from(fd));
                                break;
                            }
                            Err(Errno::INPROGRESS | Errno::INTR) => {
                                let raw = fd.as_raw_fd();
                                *connecting = Some(fd);
                                return StepStatus::Pending {
                                    fd: raw,
                                    interest: Interest::WRITABLE,
                                    deadline: Some(self.deadline),
                                };
                            }
                            Err(Errno::CONNREFUSED) => {
                                drop(fd);
                                *last_err = NetErr::Refused;
                            }
                            Err(err) => {
                                drop(fd);
                                *last_err = NetErr::Broken(err.to_string());
                            }
                        }
                    }
                    if let Some(stream) = connected_stream {
                        if self.secure {
                            if let Err(err) = self.enter_tls(stream, reg) {
                                self.result = Some(Err(err));
                                return StepStatus::Done;
                            }
                            continue;
                        }
                        return self.finish_with_transport(RealTransport::Plain(stream));
                    }
                    let err = match std::mem::replace(&mut self.phase, NetConnectPhase::Done) {
                        NetConnectPhase::Tcp { last_err, .. } => last_err,
                        _ => NetErr::Refused,
                    };
                    self.result = Some(Err(err));
                    return StepStatus::Done;
                }
                NetConnectPhase::Tls { tls, is_ip } => {
                    let is_ip = *is_ip;
                    for _ in 0..NET_TLS_STEP_BUDGET {
                        if tls.conn.wants_write() {
                            match tls.conn.write_tls(&mut tls.stream) {
                                Ok(0) => {
                                    self.abort_phase(reg);
                                    self.result = Some(Err(NetErr::Closed));
                                    return StepStatus::Done;
                                }
                                Ok(_) => continue,
                                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                                    let interest = if tls.conn.wants_read() {
                                        Interest::READABLE | Interest::WRITABLE
                                    } else {
                                        Interest::WRITABLE
                                    };
                                    return StepStatus::Pending {
                                        fd: tls.stream.as_raw_fd(),
                                        interest,
                                        deadline: Some(self.deadline),
                                    };
                                }
                                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                                Err(e)
                                    if matches!(
                                        e.kind(),
                                        ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
                                    ) =>
                                {
                                    self.abort_phase(reg);
                                    self.result = Some(Err(NetErr::Closed));
                                    return StepStatus::Done;
                                }
                                Err(e) => {
                                    let msg = e.to_string();
                                    self.abort_phase(reg);
                                    self.result = Some(Err(NetErr::Broken(msg)));
                                    return StepStatus::Done;
                                }
                            }
                        }
                        if !tls.conn.is_handshaking() {
                            let prev = std::mem::replace(&mut self.phase, NetConnectPhase::Done);
                            let NetConnectPhase::Tls { tls, .. } = prev else {
                                self.result = Some(Err(NetErr::Closed));
                                return StepStatus::Done;
                            };
                            return self.finish_with_transport(RealTransport::Tls(tls));
                        }
                        if tls.conn.wants_read() {
                            match tls.conn.read_tls(&mut tls.stream) {
                                Ok(0) => {
                                    self.abort_phase(reg);
                                    self.result = Some(Err(NetErr::Closed));
                                    return StepStatus::Done;
                                }
                                Ok(_) => {
                                    if let Err(err) = tls.conn.process_new_packets() {
                                        let mapped = map_rustls_error_for_host(err, is_ip);
                                        self.abort_phase(reg);
                                        self.result = Some(Err(mapped));
                                        return StepStatus::Done;
                                    }
                                }
                                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                                    let interest = if tls.conn.wants_write() {
                                        Interest::READABLE | Interest::WRITABLE
                                    } else {
                                        Interest::READABLE
                                    };
                                    return StepStatus::Pending {
                                        fd: tls.stream.as_raw_fd(),
                                        interest,
                                        deadline: Some(self.deadline),
                                    };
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
                                    self.abort_phase(reg);
                                    self.result = Some(Err(NetErr::Closed));
                                    return StepStatus::Done;
                                }
                                Err(e) => {
                                    let msg = e.to_string();
                                    self.abort_phase(reg);
                                    self.result = Some(Err(NetErr::Broken(msg)));
                                    return StepStatus::Done;
                                }
                            }
                        }
                    }
                    return StepStatus::Yield {
                        deadline: Some(self.deadline),
                    };
                }
                NetConnectPhase::Done => return StepStatus::Done,
            }
        }
    }

    fn should_wake_on_control(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn finish_done(mut self: Box<Self>) {
        if let Some(cb) = self.on_done.take() {
            cb(AsyncNetConnectOutput {
                started: self.started,
                idle_timeout: self.idle_timeout,
                deadline: self.deadline,
                peer: self.peer,
                result: self.result.take().unwrap_or(Err(NetErr::Closed)),
            });
        }
    }

    fn finish_cancelled(mut self: Box<Self>) {
        if let Some(cb) = self.on_done.take() {
            cb(AsyncNetConnectOutput {
                started: self.started,
                idle_timeout: self.idle_timeout,
                deadline: self.deadline,
                peer: self.peer,
                result: Err(NetErr::Closed),
            });
        }
    }
}

pub(crate) fn prepare_async_connect(
    open_connections: &std::sync::Arc<crate::HandleCounter>,
    secure: bool,
    args: &[Value],
    cancel: std::sync::Arc<AtomicBool>,
) -> Result<Option<AsyncNetConnect>, HostError> {
    let net = crate::downcast_cap::<NetworkCap>(&args[0], "Network capability");
    let NetworkCap::Real {
        allowed,
        pool,
        registry,
    } = net
    else {
        return Ok(None);
    };
    let host_str = args[1].as_text();
    let port = args[2].as_int();
    if !(1..=65535).contains(&port) {
        return Ok(None);
    }
    let port_u16 = port as u16;
    if !is_host_allowed(allowed, host_str, port_u16) || !host_named(host_str.as_bytes()) {
        return Ok(None);
    }
    let within_us = args[3].as_duration();
    if within_us <= 0 {
        return Ok(None);
    }
    let peer = Peer {
        host: host_str.to_ascii_lowercase(),
        port: port_u16,
        secure,
    };
    if pool
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .has_reusable(&peer)
    {
        return Ok(None);
    }
    if u64::from(open_connections.get()) >= MO_LIMIT_OPEN_CONNECTIONS {
        let _ = registry.evict_one_for_pressure(pool);
    }
    if u64::from(open_connections.get()) >= MO_LIMIT_OPEN_CONNECTIONS {
        return Ok(None);
    }
    let now = Instant::now();
    let dur = Duration::from_micros(within_us as u64);
    let deadline = saturating_deadline(dur);
    Ok(Some(AsyncNetConnect {
        host: host_str.to_owned(),
        port: port_u16,
        secure,
        allowed: allowed.clone(),
        started: now,
        idle_timeout: dur,
        deadline,
        peer,
        open_connections: std::sync::Arc::clone(open_connections),
        cancel,
    }))
}

pub(crate) fn finish_async_connect(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    net_cap: Option<&Value>,
    host_arg: Option<&Value>,
    port_arg: i64,
    out: AsyncNetConnectOutput,
) -> Result<Value, HostError> {
    let host_val = host_arg.unwrap_or(&Value::Unit);
    match out.result {
        Ok(socket) => {
            let return_to = net_cap.and_then(|v| {
                if let NetworkCap::Real { pool, .. } =
                    crate::downcast_cap::<NetworkCap>(v, "Network capability")
                {
                    Some((Arc::clone(pool), out.peer))
                } else {
                    None
                }
            });
            let ok_tag = find_case_tag(types, result_ty, "Ok");
            let conn_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
            let real_conn = RealConnection {
                socket: Some(socket),
                started: out.started,
                idle_timeout: out.idle_timeout,
                total_deadline: Some(out.deadline),
                return_to,
                websocket: ClientFrames::new(),
            };
            let conn_cap = ConnectionCap::Real(RefCell::new(real_conn));
            let val = heap.alloc_capability(Capability::Connection, conn_ty, Rc::new(conn_cap))?;
            make_network_ok(heap, types, result_ty, val)
        }
        Err(err) => make_network_error(heap, types, result_ty, err, host_val, port_arg),
    }
}

pub(crate) struct AsyncConnSend {
    socket: SocketLease,
    bytes: Vec<u8>,
    deadline: Instant,
    cancel: std::sync::Arc<AtomicBool>,
}

pub(crate) struct AsyncConnSendOutput {
    socket: SocketLease,
    result: Result<(), NetErr>,
}

impl AsyncConnSend {
    pub(crate) fn run(mut self) -> AsyncConnSendOutput {
        let result = transport_send_all(
            &mut self.socket.transport,
            &self.bytes,
            self.deadline,
            Some(self.cancel.as_ref()),
        );
        AsyncConnSendOutput {
            socket: self.socket,
            result,
        }
    }

    #[cfg(unix)]
    pub(crate) fn into_reactor_op(
        self,
        on_done: Box<dyn FnOnce(AsyncConnSendOutput) + Send + 'static>,
    ) -> Box<dyn ReactorOp> {
        Box::new(NetSendOp {
            socket: Some(self.socket),
            bytes: self.bytes,
            written: 0,
            deadline: self.deadline,
            cancel: self.cancel,
            result: None,
            on_done: Some(on_done),
        })
    }
}

#[cfg(unix)]
struct NetSendOp {
    socket: Option<SocketLease>,
    bytes: Vec<u8>,
    written: usize,
    deadline: Instant,
    cancel: Arc<AtomicBool>,
    result: Option<Result<(), NetErr>>,
    on_done: Option<Box<dyn FnOnce(AsyncConnSendOutput) + Send + 'static>>,
}

#[cfg(unix)]
impl ReactorOp for NetSendOp {
    fn step(&mut self, _reg: &mut OpReg<'_>, now: Instant) -> StepStatus {
        use mio::Interest;
        use rustix::io::Errno;
        use rustix::net::{SendFlags, send};

        if self.cancel.load(Ordering::Acquire) {
            self.result = Some(Err(NetErr::Closed));
            return StepStatus::Done;
        }
        if now >= self.deadline {
            self.result = Some(Err(NetErr::TimedOut));
            return StepStatus::Done;
        }
        if self.bytes.is_empty() {
            self.result = Some(Ok(()));
            return StepStatus::Done;
        }
        let Some(socket) = self.socket.as_mut() else {
            self.result = Some(Err(NetErr::Closed));
            return StepStatus::Done;
        };
        let fd = transport_raw_fd(&socket.transport);
        #[cfg(target_os = "linux")]
        let flags = SendFlags::NOSIGNAL;
        #[cfg(not(target_os = "linux"))]
        let flags = SendFlags::empty();

        match &mut socket.transport {
            RealTransport::Plain(stream) => {
                while self.written < self.bytes.len() {
                    match send(stream.as_fd(), &self.bytes[self.written..], flags) {
                        Ok(0) | Err(Errno::PIPE | Errno::CONNRESET) => {
                            self.result = Some(Err(NetErr::Closed));
                            return StepStatus::Done;
                        }
                        Ok(sent) => self.written += sent,
                        Err(Errno::INTR) => continue,
                        Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => {
                            return StepStatus::Pending {
                                fd,
                                interest: Interest::WRITABLE,
                                deadline: Some(self.deadline),
                            };
                        }
                        Err(err) => {
                            self.result = Some(Err(NetErr::Broken(err.to_string())));
                            return StepStatus::Done;
                        }
                    }
                }
                self.result = Some(Ok(()));
                StepStatus::Done
            }
            #[cfg(target_os = "linux")]
            RealTransport::Unix(stream) => {
                while self.written < self.bytes.len() {
                    match send(stream.as_fd(), &self.bytes[self.written..], flags) {
                        Ok(0) | Err(Errno::PIPE | Errno::CONNRESET) => {
                            self.result = Some(Err(NetErr::Closed));
                            return StepStatus::Done;
                        }
                        Ok(sent) => self.written += sent,
                        Err(Errno::INTR) => continue,
                        Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => {
                            return StepStatus::Pending {
                                fd,
                                interest: Interest::WRITABLE,
                                deadline: Some(self.deadline),
                            };
                        }
                        Err(err) => {
                            self.result = Some(Err(NetErr::Broken(err.to_string())));
                            return StepStatus::Done;
                        }
                    }
                }
                self.result = Some(Ok(()));
                StepStatus::Done
            }
            RealTransport::Tls(tls) => {
                for _ in 0..NET_TLS_STEP_BUDGET {
                    while tls.conn.wants_write() {
                        match tls.conn.write_tls(&mut tls.stream) {
                            Ok(0) => {
                                self.result = Some(Err(NetErr::Closed));
                                return StepStatus::Done;
                            }
                            Ok(_) => {}
                            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                                return StepStatus::Pending {
                                    fd,
                                    interest: Interest::WRITABLE,
                                    deadline: Some(self.deadline),
                                };
                            }
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
                                ) =>
                            {
                                self.result = Some(Err(NetErr::Closed));
                                return StepStatus::Done;
                            }
                            Err(e) => {
                                self.result = Some(Err(NetErr::Broken(e.to_string())));
                                return StepStatus::Done;
                            }
                        }
                    }
                    if self.written >= self.bytes.len() {
                        self.result = Some(Ok(()));
                        return StepStatus::Done;
                    }
                    match tls.conn.writer().write(&self.bytes[self.written..]) {
                        Ok(0) => {
                            self.result = Some(Err(NetErr::Closed));
                            return StepStatus::Done;
                        }
                        Ok(n) => self.written += n,
                        Err(e) => {
                            self.result = Some(Err(NetErr::Broken(e.to_string())));
                            return StepStatus::Done;
                        }
                    }
                }
                StepStatus::Yield {
                    deadline: Some(self.deadline),
                }
            }
        }
    }

    fn should_wake_on_control(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn finish_done(mut self: Box<Self>) {
        if let Some(cb) = self.on_done.take()
            && let Some(socket) = self.socket.take()
        {
            cb(AsyncConnSendOutput {
                socket,
                result: self.result.take().unwrap_or(Err(NetErr::Closed)),
            });
        }
    }

    fn finish_cancelled(mut self: Box<Self>) {
        if let Some(cb) = self.on_done.take()
            && let Some(socket) = self.socket.take()
        {
            cb(AsyncConnSendOutput {
                socket,
                result: Err(NetErr::Closed),
            });
        }
    }
}

pub(crate) fn prepare_async_send(
    args: &[Value],
    cancel: std::sync::Arc<AtomicBool>,
) -> Option<AsyncConnSend> {
    let ConnectionCap::Real(cell) =
        crate::downcast_cap::<ConnectionCap>(&args[0], "Connection capability")
    else {
        return None;
    };
    let mut real = cell.borrow_mut();
    let deadline = real.op_deadline();
    let socket = real.socket.take()?;
    Some(AsyncConnSend {
        socket,
        bytes: args[1].as_bytes().to_vec(),
        deadline,
        cancel,
    })
}

pub(crate) fn finish_async_send(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    conn_cap: Option<&Value>,
    out: AsyncConnSendOutput,
) -> Result<Value, HostError> {
    if let Some(v) = conn_cap
        && let ConnectionCap::Real(cell) =
            crate::downcast_cap::<ConnectionCap>(v, "Connection capability")
    {
        cell.borrow_mut().socket = Some(out.socket);
    }
    match out.result {
        Ok(()) => make_network_ok(heap, types, result_ty, Value::Unit),
        Err(err) => make_network_error(heap, types, result_ty, err, &Value::Unit, 0),
    }
}

pub(crate) struct AsyncConnRecv {
    socket: SocketLease,
    most: usize,
    deadline: Instant,
    cancel: std::sync::Arc<AtomicBool>,
}

pub(crate) struct AsyncConnRecvOutput {
    socket: SocketLease,
    result: Result<Vec<u8>, NetErr>,
}

impl AsyncConnRecv {
    pub(crate) fn run(mut self) -> AsyncConnRecvOutput {
        let mut buf = vec![0u8; self.most];
        let result = transport_receive_some(
            &mut self.socket.transport,
            &mut buf,
            self.deadline,
            Some(self.cancel.as_ref()),
        )
        .map(|n| {
            buf.truncate(n);
            buf
        });
        AsyncConnRecvOutput {
            socket: self.socket,
            result,
        }
    }

    #[cfg(unix)]
    pub(crate) fn into_reactor_op(
        self,
        on_done: Box<dyn FnOnce(AsyncConnRecvOutput) + Send + 'static>,
    ) -> Box<dyn ReactorOp> {
        Box::new(NetRecvOp {
            socket: Some(self.socket),
            most: self.most,
            buf: Vec::new(),
            deadline: self.deadline,
            cancel: self.cancel,
            result: None,
            on_done: Some(on_done),
        })
    }
}

#[cfg(unix)]
struct NetRecvOp {
    socket: Option<SocketLease>,
    most: usize,
    buf: Vec<u8>,
    deadline: Instant,
    cancel: Arc<AtomicBool>,
    result: Option<Result<Vec<u8>, NetErr>>,
    on_done: Option<Box<dyn FnOnce(AsyncConnRecvOutput) + Send + 'static>>,
}

#[cfg(unix)]
impl ReactorOp for NetRecvOp {
    fn step(&mut self, _reg: &mut OpReg<'_>, now: Instant) -> StepStatus {
        use mio::Interest;

        if self.cancel.load(Ordering::Acquire) {
            self.result = Some(Err(NetErr::Closed));
            return StepStatus::Done;
        }
        if now >= self.deadline {
            self.result = Some(Err(NetErr::TimedOut));
            return StepStatus::Done;
        }
        let Some(socket) = self.socket.as_mut() else {
            self.result = Some(Err(NetErr::Closed));
            return StepStatus::Done;
        };
        let fd = transport_raw_fd(&socket.transport);
        let step_cap = self.most.min(NET_RECV_STEP_MAX_BYTES);
        if self.buf.len() != step_cap {
            self.buf.resize(step_cap, 0);
        }
        let dst: &mut [u8] = &mut self.buf[..step_cap];

        match &mut socket.transport {
            RealTransport::Plain(stream) => loop {
                match stream.read(dst) {
                    Ok(n) => {
                        self.buf.truncate(n);
                        self.result = Some(Ok(std::mem::take(&mut self.buf)));
                        return StepStatus::Done;
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        return StepStatus::Pending {
                            fd,
                            interest: Interest::READABLE,
                            deadline: Some(self.deadline),
                        };
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == ErrorKind::ConnectionReset => {
                        self.result = Some(Err(NetErr::Closed));
                        return StepStatus::Done;
                    }
                    Err(e) => {
                        self.result = Some(Err(NetErr::Broken(e.to_string())));
                        return StepStatus::Done;
                    }
                }
            },
            #[cfg(target_os = "linux")]
            RealTransport::Unix(stream) => loop {
                match stream.read(dst) {
                    Ok(n) => {
                        self.buf.truncate(n);
                        self.result = Some(Ok(std::mem::take(&mut self.buf)));
                        return StepStatus::Done;
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        return StepStatus::Pending {
                            fd,
                            interest: Interest::READABLE,
                            deadline: Some(self.deadline),
                        };
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == ErrorKind::ConnectionReset => {
                        self.result = Some(Err(NetErr::Closed));
                        return StepStatus::Done;
                    }
                    Err(e) => {
                        self.result = Some(Err(NetErr::Broken(e.to_string())));
                        return StepStatus::Done;
                    }
                }
            },
            RealTransport::Tls(tls) => {
                for _ in 0..NET_TLS_STEP_BUDGET {
                    match tls.conn.reader().read(dst) {
                        Ok(n) => {
                            self.buf.truncate(n);
                            self.result = Some(Ok(std::mem::take(&mut self.buf)));
                            return StepStatus::Done;
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset
                            ) =>
                        {
                            self.result = Some(Err(NetErr::Closed));
                            return StepStatus::Done;
                        }
                        Err(e) => {
                            self.result = Some(Err(NetErr::Broken(e.to_string())));
                            return StepStatus::Done;
                        }
                    }

                    if tls.conn.wants_write() {
                        match tls.conn.write_tls(&mut tls.stream) {
                            Ok(0) => {
                                self.result = Some(Err(NetErr::Closed));
                                return StepStatus::Done;
                            }
                            Ok(_) => continue,
                            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                                let interest = if tls.conn.wants_read() {
                                    Interest::READABLE | Interest::WRITABLE
                                } else {
                                    Interest::WRITABLE
                                };
                                return StepStatus::Pending {
                                    fd,
                                    interest,
                                    deadline: Some(self.deadline),
                                };
                            }
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
                                ) =>
                            {
                                self.result = Some(Err(NetErr::Closed));
                                return StepStatus::Done;
                            }
                            Err(e) => {
                                self.result = Some(Err(NetErr::Broken(e.to_string())));
                                return StepStatus::Done;
                            }
                        }
                    }

                    match tls.conn.read_tls(&mut tls.stream) {
                        Ok(0) => {
                            if let Err(err) = tls.conn.process_new_packets() {
                                self.result = Some(Err(map_rustls_error(err)));
                                return StepStatus::Done;
                            }
                            match tls.conn.reader().read(dst) {
                                Ok(n) => {
                                    self.buf.truncate(n);
                                    self.result = Some(Ok(std::mem::take(&mut self.buf)));
                                }
                                Err(e)
                                    if matches!(
                                        e.kind(),
                                        ErrorKind::WouldBlock
                                            | ErrorKind::UnexpectedEof
                                            | ErrorKind::ConnectionReset
                                    ) =>
                                {
                                    self.result = Some(Err(NetErr::Closed));
                                }
                                Err(e) => {
                                    self.result = Some(Err(NetErr::Broken(e.to_string())));
                                }
                            }
                            return StepStatus::Done;
                        }
                        Ok(_) => {
                            if let Err(err) = tls.conn.process_new_packets() {
                                self.result = Some(Err(map_rustls_error(err)));
                                return StepStatus::Done;
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            let interest = if tls.conn.wants_write() {
                                Interest::READABLE | Interest::WRITABLE
                            } else {
                                Interest::READABLE
                            };
                            return StepStatus::Pending {
                                fd,
                                interest,
                                deadline: Some(self.deadline),
                            };
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
                            ) =>
                        {
                            self.result = Some(Err(NetErr::Closed));
                            return StepStatus::Done;
                        }
                        Err(e) => {
                            self.result = Some(Err(NetErr::Broken(e.to_string())));
                            return StepStatus::Done;
                        }
                    }
                }
                StepStatus::Yield {
                    deadline: Some(self.deadline),
                }
            }
        }
    }

    fn should_wake_on_control(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn finish_done(mut self: Box<Self>) {
        if let Some(cb) = self.on_done.take()
            && let Some(socket) = self.socket.take()
        {
            cb(AsyncConnRecvOutput {
                socket,
                result: self.result.take().unwrap_or(Err(NetErr::Closed)),
            });
        }
    }

    fn finish_cancelled(mut self: Box<Self>) {
        if let Some(cb) = self.on_done.take()
            && let Some(socket) = self.socket.take()
        {
            cb(AsyncConnRecvOutput {
                socket,
                result: Err(NetErr::Closed),
            });
        }
    }
}

pub(crate) fn prepare_async_recv(
    args: &[Value],
    cancel: std::sync::Arc<AtomicBool>,
) -> Result<Option<AsyncConnRecv>, HostError> {
    let most = args[1].as_int();
    if most < 1 || (most as u64) > MO_LIMIT_RECEIVE_BYTES {
        return Err(HostError::Bug {
            reason: "most below 1 or above the receive limit",
            detail: None,
        });
    }
    let ConnectionCap::Real(cell) =
        crate::downcast_cap::<ConnectionCap>(&args[0], "Connection capability")
    else {
        return Ok(None);
    };
    let mut real = cell.borrow_mut();
    let deadline = real.op_deadline();
    let Some(socket) = real.socket.take() else {
        return Ok(None);
    };
    Ok(Some(AsyncConnRecv {
        socket,
        most: most as usize,
        deadline,
        cancel,
    }))
}

pub(crate) fn finish_async_recv(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    conn_cap: Option<&Value>,
    out: AsyncConnRecvOutput,
) -> Result<Value, HostError> {
    if let Some(v) = conn_cap
        && let ConnectionCap::Real(cell) =
            crate::downcast_cap::<ConnectionCap>(v, "Connection capability")
    {
        cell.borrow_mut().socket = Some(out.socket);
    }
    match out.result {
        Ok(bytes) => {
            let val = heap.alloc_bytes(bytes)?;
            make_network_ok(heap, types, result_ty, val)
        }
        Err(err) => make_network_error(heap, types, result_ty, err, &Value::Unit, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn make_ca_and_leaf(
        sans: Vec<String>,
    ) -> (
        CertificateDer<'static>,
        CertificateDer<'static>,
        rustls::pki_types::PrivateKeyDer<'static>,
    ) {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::from_params(&ca_params, &ca_key);

        let leaf_key = KeyPair::generate().unwrap();
        let leaf_params = CertificateParams::new(sans).unwrap();
        let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

        let ca_der = ca_cert.der().clone();
        let leaf_der = leaf_cert.der().clone();
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into());
        (ca_der, leaf_der, key_der)
    }

    #[test]
    fn pure_rust_rustls_loopback_handshake_verify_and_io() {
        let (ca_der, leaf_der, key_der) =
            make_ca_and_leaf(vec!["127.0.0.1".to_string(), "localhost".to_string()]);
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![leaf_der], key_der)
                .unwrap(),
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let srv_cfg = Arc::clone(&server_cfg);
        let handle = std::thread::spawn(move || {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().unwrap();
                let mut conn = rustls::ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
                let mut stream = rustls::Stream::new(&mut conn, &mut sock);
                let mut req = [0u8; 64];
                if let Ok(n) = stream.read(&mut req)
                    && n > 0
                {
                    let _ = stream.write_all(&req[..n]);
                    let _ = stream.flush();
                    conn.send_close_notify();
                    let _ = conn.write_tls(&mut sock);
                }
            }
        });

        let deadline = Instant::now() + Duration::from_secs(5);

        let mut trusted_store = RootCertStore::empty();
        trusted_store.add(ca_der.clone()).unwrap();
        let trusted_store = Arc::new(trusted_store);
        let tcp = open_tcp_socket(&[addr], deadline).unwrap();
        let tls =
            tls_handshake_with_store(tcp, "127.0.0.1", deadline, Arc::clone(&trusted_store), None)
                .expect("trusted IP SAN handshake");
        let open_conns = std::sync::Arc::new(crate::HandleCounter::new(1));
        let mut rconn = RealConnection {
            socket: Some(SocketLease {
                transport: RealTransport::Tls(Box::new(tls)),
                open_connections: std::sync::Arc::clone(&open_conns),
            }),
            started: Instant::now(),
            idle_timeout: Duration::from_secs(5),
            total_deadline: Some(deadline),
            return_to: None,
            websocket: ClientFrames::new(),
        };
        real_send_all(&mut rconn, b"ping-tls", None).unwrap();
        let mut buf = [0u8; 64];
        let n = real_receive_some(&mut rconn, &mut buf, None).unwrap();
        assert_eq!(&buf[..n], b"ping-tls");
        let eof = real_receive_some(&mut rconn, &mut buf, None).unwrap();
        assert_eq!(eof, 0);
        drop(rconn);
        assert_eq!(open_conns.get(), 0);

        let tcp = open_tcp_socket(&[addr], deadline).unwrap();
        let tls =
            tls_handshake_with_store(tcp, "localhost", deadline, Arc::clone(&trusted_store), None)
                .expect("trusted DNS SAN handshake");
        let mut rconn = RealConnection {
            socket: Some(SocketLease {
                transport: RealTransport::Tls(Box::new(tls)),
                open_connections: std::sync::Arc::new(crate::HandleCounter::new(1)),
            }),
            started: Instant::now(),
            idle_timeout: Duration::from_secs(5),
            total_deadline: Some(deadline),
            return_to: None,
            websocket: ClientFrames::new(),
        };
        real_send_all(&mut rconn, b"sni", None).unwrap();
        let n = real_receive_some(&mut rconn, &mut buf, None).unwrap();
        assert_eq!(&buf[..n], b"sni");
        drop(rconn);

        let (other_ca, _, _) = make_ca_and_leaf(vec!["other.example".to_string()]);
        let mut wrong_store = RootCertStore::empty();
        wrong_store.add(other_ca).unwrap();
        let tcp = open_tcp_socket(&[addr], deadline).unwrap();
        let err = tls_handshake_with_store(tcp, "127.0.0.1", deadline, Arc::new(wrong_store), None)
            .err()
            .expect("untrusted cert must fail");
        assert!(matches!(err, NetErr::Certificate(_)), "got {err:?}");

        let tcp = open_tcp_socket(&[addr], deadline).unwrap();
        let err = tls_handshake_with_store(
            tcp,
            "wrong.example",
            deadline,
            Arc::clone(&trusted_store),
            None,
        )
        .err()
        .expect("wrong hostname must fail");
        assert!(matches!(err, NetErr::Certificate(_)), "got {err:?}");

        handle.join().unwrap();

        let plain_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let plain_addr = plain_listener.local_addr().unwrap();
        let plain_thread = std::thread::spawn(move || {
            let (mut s1, _) = plain_listener.accept().unwrap();
            let _ = s1.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
            let _ = s1.flush();
            let (s2, _) = plain_listener.accept().unwrap();
            drop(s2);
        });
        let tcp = open_tcp_socket(&[plain_addr], deadline).unwrap();
        let err =
            tls_handshake_with_store(tcp, "127.0.0.1", deadline, Arc::clone(&trusted_store), None)
                .err()
                .expect("plain HTTP must fail TLS");
        assert!(matches!(err, NetErr::Broken(_)), "got {err:?}");

        let tcp = open_tcp_socket(&[plain_addr], deadline).unwrap();
        let err = tls_handshake_with_store(tcp, "127.0.0.1", deadline, trusted_store, None)
            .err()
            .expect("raw close must fail TLS");
        assert!(matches!(err, NetErr::Closed), "got {err:?}");
        plain_thread.join().unwrap();

        let s1 = load_root_store().expect("default root store");
        let s2 = load_root_store().expect("cached default root store");
        assert!(Arc::ptr_eq(&s1, &s2));
    }

    #[test]
    fn outbound_stream_resets_idle_timeout_per_chunk_and_aborts_on_stall_or_stop() {
        let slow_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let slow_addr = slow_listener.local_addr().unwrap();
        let slow_thread = std::thread::spawn(move || {
            let (mut sock, _) = slow_listener.accept().unwrap();
            let mut req = [0u8; 32];
            let _ = sock.read(&mut req);
            for i in 0..8 {
                std::thread::sleep(Duration::from_millis(70));
                let _ = sock.write_all(format!("c{i};").as_bytes());
                let _ = sock.flush();
            }
        });

        let stop = AtomicBool::new(false);
        let mut out = OutboundStream::connect(
            "127.0.0.1",
            slow_addr.port(),
            false,
            Duration::from_secs(2),
            Duration::from_millis(350),
            Duration::from_secs(3),
        )
        .unwrap();
        out.send_all(b"hi", &stop).unwrap();
        let mut received = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            let n = out.recv_some(&mut buf, &stop).unwrap();
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
        }
        assert_eq!(received, b"c0;c1;c2;c3;c4;c5;c6;c7;");
        slow_thread.join().unwrap();

        let silent_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let silent_addr = silent_listener.local_addr().unwrap();
        let (_hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
        let silent_thread = std::thread::spawn(move || {
            let (_sock, _) = silent_listener.accept().unwrap();
            let _ = hold_rx.recv();
        });
        let mut stalled = OutboundStream::connect(
            "127.0.0.1",
            silent_addr.port(),
            false,
            Duration::from_secs(2),
            Duration::from_millis(120),
            Duration::from_secs(5),
        )
        .unwrap();
        let err = stalled.recv_some(&mut buf, &stop).unwrap_err();
        assert_eq!(err, OutboundError::TimedOut);
        drop(_hold_tx);
        silent_thread.join().unwrap();

        let stop_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stop_addr = stop_listener.local_addr().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let stop_peer = std::thread::spawn(move || {
            let (_sock, _) = stop_listener.accept().unwrap();
            let _ = done_rx.recv();
        });
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_trigger = Arc::clone(&stop_flag);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            stop_trigger.store(true, Ordering::Relaxed);
        });
        let mut aborted = OutboundStream::connect(
            "127.0.0.1",
            stop_addr.port(),
            false,
            Duration::from_secs(2),
            Duration::from_secs(5),
            Duration::from_secs(10),
        )
        .unwrap();
        let t0 = Instant::now();
        let err = aborted.recv_some(&mut buf, &stop_flag).unwrap_err();
        assert_eq!(err, OutboundError::Closed);
        assert!(t0.elapsed() < Duration::from_secs(1));
        drop(done_tx);
        stop_peer.join().unwrap();
    }

    #[test]
    fn find_scripted_reply_ignores_shadow_user_enum() {
        use mo_bytecode::{NO_INDEX, TypeCase, TypeDef, TypeField, TypeKind};
        let empty_case = |name: &str| TypeCase {
            name_idx: 0,
            name: name.to_string(),
            fields: Vec::new(),
            unnamed: false,
        };
        let prim = |kind: TypeKind| TypeDef {
            kind,
            parameters: Vec::new(),
            result: NO_INDEX,
            function: NO_INDEX,
            capability: None,
            name_idx: None,
            name: None,
            fields: Vec::new(),
            cases: Vec::new(),
            is_reference: false,
            has_fields: false,
        };
        let shadow = TypeDef {
            kind: TypeKind::Choice,
            parameters: Vec::new(),
            result: NO_INDEX,
            function: NO_INDEX,
            capability: None,
            name_idx: None,
            name: Some("User.Shadow".to_string()),
            fields: Vec::new(),
            cases: vec![empty_case("ReplyBytes"), empty_case("B"), empty_case("C")],
            is_reference: false,
            has_fields: false,
        };
        let text = prim(TypeKind::Text);
        let int = prim(TypeKind::Int);
        let bytes = prim(TypeKind::Bytes);
        let net_err = TypeDef {
            kind: TypeKind::Choice,
            parameters: Vec::new(),
            result: NO_INDEX,
            function: NO_INDEX,
            capability: None,
            name_idx: None,
            name: Some("NetworkError".to_string()),
            fields: Vec::new(),
            cases: vec![
                TypeCase {
                    name_idx: 0,
                    name: "UnknownHost".to_string(),
                    fields: vec![TypeField {
                        name_idx: None,
                        name: Some("host".to_string()),
                        ty: 1,
                    }],
                    unnamed: false,
                },
                TypeCase {
                    name_idx: 1,
                    name: "Refused".to_string(),
                    fields: vec![
                        TypeField {
                            name_idx: None,
                            name: Some("host".to_string()),
                            ty: 1,
                        },
                        TypeField {
                            name_idx: None,
                            name: Some("port".to_string()),
                            ty: 2,
                        },
                    ],
                    unnamed: false,
                },
                empty_case("TimedOut"),
                empty_case("Closed"),
                TypeCase {
                    name_idx: 4,
                    name: "Broken".to_string(),
                    fields: vec![TypeField {
                        name_idx: None,
                        name: Some("reason".to_string()),
                        ty: 1,
                    }],
                    unnamed: false,
                },
                TypeCase {
                    name_idx: 5,
                    name: "Certificate".to_string(),
                    fields: vec![TypeField {
                        name_idx: None,
                        name: Some("reason".to_string()),
                        ty: 1,
                    }],
                    unnamed: false,
                },
            ],
            is_reference: true,
            has_fields: true,
        };
        let real_reply = TypeDef {
            kind: TypeKind::Choice,
            parameters: Vec::new(),
            result: NO_INDEX,
            function: NO_INDEX,
            capability: None,
            name_idx: None,
            name: Some("Network.ScriptedReply".to_string()),
            fields: Vec::new(),
            cases: vec![
                TypeCase {
                    name_idx: 0,
                    name: "ReplyBytes".to_string(),
                    fields: vec![TypeField {
                        name_idx: None,
                        name: Some("bytes".to_string()),
                        ty: 3,
                    }],
                    unnamed: false,
                },
                TypeCase {
                    name_idx: 1,
                    name: "ReplyFail".to_string(),
                    fields: vec![TypeField {
                        name_idx: None,
                        name: Some("error".to_string()),
                        ty: 4,
                    }],
                    unnamed: false,
                },
                TypeCase {
                    name_idx: 2,
                    name: "ReplyTruncateAfter".to_string(),
                    fields: vec![TypeField {
                        name_idx: None,
                        name: Some("bytes".to_string()),
                        ty: 2,
                    }],
                    unnamed: false,
                },
            ],
            is_reference: true,
            has_fields: true,
        };
        let table = TypeTable::from_raw(
            vec![shadow, text, int, bytes, net_err, real_reply],
            Vec::new(),
        );
        assert_eq!(find_scripted_reply_type(&table), Some(5));
    }

    #[test]
    fn ssrf_ip_classification_and_allowlist_rules() {
        use std::net::IpAddr;

        for non_global in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.1.1",
            "192.0.2.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::1",
            "2002:7f00:0001::1",
            "2001:0000:4136:e378:8000:63bf:3fff:fdd2",
        ] {
            let ip: IpAddr = non_global.parse().expect("valid ip literal");
            assert!(!is_global_ip(ip), "{non_global} must be non-global");
        }
        for global in ["93.184.216.34", "1.1.1.1", "2606:2800:220:1::1"] {
            let ip: IpAddr = global.parse().expect("valid ip literal");
            assert!(is_global_ip(ip), "{global} must be global");
        }

        let loopback4: IpAddr = "127.0.0.1".parse().unwrap();
        let loopback6: IpAddr = "::1".parse().unwrap();
        let mapped_loopback: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let metadata: IpAddr = "169.254.169.254".parse().unwrap();
        let public4: IpAddr = "93.184.216.34".parse().unwrap();

        assert!(!is_resolved_ip_allowed("127.0.0.1", 80, loopback4, &None));
        assert!(!is_resolved_ip_allowed("localhost", 80, loopback4, &None));
        assert!(!is_resolved_ip_allowed(
            "169.254.169.254",
            80,
            metadata,
            &None
        ));
        assert!(is_resolved_ip_allowed("example.com", 443, public4, &None));

        let evil_rules = Some(vec![TargetRule {
            host: "evil.example".to_string(),
            port: 0,
        }]);
        assert!(!is_resolved_ip_allowed(
            "evil.example",
            80,
            loopback4,
            &evil_rules
        ));
        assert!(!is_resolved_ip_allowed(
            "evil.example",
            80,
            mapped_loopback,
            &evil_rules
        ));
        assert!(!is_resolved_ip_allowed(
            "evil.example",
            80,
            metadata,
            &evil_rules
        ));
        assert!(is_resolved_ip_allowed(
            "evil.example",
            80,
            public4,
            &evil_rules
        ));

        let local_ip_rules = Some(vec![TargetRule {
            host: "127.0.0.1".to_string(),
            port: 8080,
        }]);
        assert!(is_resolved_ip_allowed(
            "127.0.0.1",
            8080,
            loopback4,
            &local_ip_rules
        ));
        assert!(!is_resolved_ip_allowed(
            "127.0.0.1",
            8081,
            loopback4,
            &local_ip_rules
        ));
        assert!(is_resolved_ip_allowed(
            "127.0.0.1",
            8080,
            mapped_loopback,
            &local_ip_rules
        ));
        assert!(!is_resolved_ip_allowed(
            "127.0.0.1",
            8080,
            metadata,
            &local_ip_rules
        ));

        let localhost_rules = Some(vec![TargetRule {
            host: "localhost".to_string(),
            port: 0,
        }]);
        assert!(is_resolved_ip_allowed(
            "localhost",
            80,
            loopback4,
            &localhost_rules
        ));
        assert!(is_resolved_ip_allowed(
            "localhost",
            80,
            loopback6,
            &localhost_rules
        ));
        assert!(!is_resolved_ip_allowed(
            "localhost",
            80,
            metadata,
            &localhost_rules
        ));
    }

    #[test]
    fn allow_hosts_isolates_connection_pool() {
        use mo_bytecode::{NO_INDEX, TypeDef, TypeKind};

        let types = TypeTable::from_raw(
            vec![
                TypeDef {
                    kind: TypeKind::Capability,
                    parameters: Vec::new(),
                    result: NO_INDEX,
                    function: NO_INDEX,
                    capability: Some(mo_bytecode::Capability::Network),
                    name_idx: None,
                    name: Some("Network".to_string()),
                    fields: Vec::new(),
                    cases: Vec::new(),
                    is_reference: true,
                    has_fields: false,
                },
                TypeDef {
                    kind: TypeKind::Text,
                    parameters: Vec::new(),
                    result: NO_INDEX,
                    function: NO_INDEX,
                    capability: None,
                    name_idx: None,
                    name: Some("Text".to_string()),
                    fields: Vec::new(),
                    cases: Vec::new(),
                    is_reference: true,
                    has_fields: false,
                },
                TypeDef {
                    kind: TypeKind::List,
                    parameters: vec![1],
                    result: NO_INDEX,
                    function: NO_INDEX,
                    capability: None,
                    name_idx: None,
                    name: None,
                    fields: Vec::new(),
                    cases: Vec::new(),
                    is_reference: true,
                    has_fields: false,
                },
            ],
            Vec::new(),
        );
        let heap = Heap::new(1 << 20);
        let mut ctx = crate::HostContext::stdio(Vec::new(), Vec::new());
        let parent = ctx.make_real_capability(&heap, &types, 0).expect("net cap");
        let mut host_list = std::collections::VecDeque::new();
        host_list.push_back(heap.alloc_text("example.com".into()).expect("host"));
        let hosts = heap.alloc_list(host_list).expect("host list");
        let child = ctx
            .call(
                &heap,
                &types,
                HostOpId::NetworkAllowHosts,
                0,
                &[parent.clone(), hosts],
            )
            .expect("allow_hosts");
        let parent_cap = crate::downcast_cap::<NetworkCap>(&parent, "parent");
        let child_cap = crate::downcast_cap::<NetworkCap>(&child, "child");
        let isolated = matches!(
            (parent_cap, child_cap),
            (
                NetworkCap::Real { pool: p1, .. },
                NetworkCap::Real {
                    pool: p2,
                    allowed: Some(rules),
                    ..
                },
            ) if !Arc::ptr_eq(p1, p2) && rules.len() == 1 && rules[0].host == "example.com"
        );
        assert!(isolated, "narrowed Network must isolate connection pool");
    }

    #[test]
    fn cross_pool_eviction_prevents_sibling_starvation_while_keeping_pools_isolated() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let accept_t = std::thread::spawn(move || listener.accept().expect("accept").0);
        let client = TcpStream::connect(addr).expect("connect");
        let _server_side = accept_t.join().expect("join");

        let open_conns = Arc::new(crate::HandleCounter::new(0));
        let res = crate::HandleReservation::acquire(
            &open_conns,
            MO_LIMIT_OPEN_CONNECTIONS,
            "too many connections",
        )
        .expect("reserve");
        assert_eq!(open_conns.get(), 1);

        let registry = Arc::new(ConnectionPoolRegistry::default());
        let pool_a = registry.new_pool();
        let pool_b = registry.new_pool();
        let peer = Peer {
            host: "127.0.0.1".to_string(),
            port: addr.port(),
            secure: false,
        };
        pool_a
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .idle
            .push_back((
                peer.clone(),
                Instant::now(),
                SocketLease {
                    transport: RealTransport::Plain(client),
                    open_connections: res.retain(),
                },
            ));

        assert!(
            pool_b
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take(&peer)
                .is_none(),
            "sibling pool must never check out another pool's connection"
        );
        assert!(registry.evict_one_for_pressure(&pool_b));
        assert_eq!(
            open_conns.get(),
            0,
            "evicting idle sibling connection must release open_connections slot"
        );
    }
}
