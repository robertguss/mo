#![forbid(unsafe_code)]

//! Native in-worker TLS and plaintext socket stream wrapper (`ClientStream`).
//!
//! Accepts raw TCP connections on the listener thread preserving true peer IP, runs
//! `rustls` server handshakes inside worker threads under `MO_LIMIT_API_TLS_HANDSHAKE_US`,
//! and provides safe non-blocking read/write helpers for poll-based HTTP, SSE, and WebSocket pools.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustls::{ServerConfig, ServerConnection, StreamOwned};

const TLS_RECORD_BUF_LIMIT: usize = 64 << 10;
const TLS_WRITE_CHUNK_BYTES: usize = 16 << 10;

/// Loaded TLS server certificate chain and private key shared across workers.
#[derive(Clone)]
pub(crate) struct TlsServerConfig {
    config: Arc<ServerConfig>,
}

impl TlsServerConfig {
    /// Loads a PEM certificate chain and PKCS#8/PKCS#1/SEC1 private key from disk.
    pub(crate) fn load(cert: &Path, key: &Path) -> Result<Self, String> {
        let read =
            |path: &Path| std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()));
        let certs = rustls_pemfile::certs(&mut read(cert)?.as_slice())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("{}: {e}", cert.display()))?;
        let key_der = rustls_pemfile::private_key(&mut read(key)?.as_slice())
            .map_err(|e| format!("{}: {e}", key.display()))?
            .ok_or_else(|| format!("{}: no private key in this file", key.display()))?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_no_client_auth()
            .with_single_cert(certs, key_der)
            .map_err(|e| format!("{}: {e}", cert.display()))?;
        Ok(Self {
            config: Arc::new(config),
        })
    }

    /// Wraps an accepted TCP connection in a pending `rustls::ServerConnection` ready for
    /// worker-thread handshake completion.
    pub(crate) fn wrap_stream(&self, sock: TcpStream) -> Option<ClientStream> {
        let mut conn = ServerConnection::new(Arc::clone(&self.config)).ok()?;
        conn.set_buffer_limit(Some(TLS_RECORD_BUF_LIMIT));
        Some(ClientStream::Tls(Box::new(StreamOwned::new(conn, sock))))
    }
}

/// Client socket stream supporting both plaintext TCP and native in-process `rustls` TLS.
pub(crate) enum ClientStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
}

impl ClientStream {
    pub(crate) fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(s) => s,
            Self::Tls(t) => &t.sock,
        }
    }

    pub(crate) fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.tcp().peer_addr()
    }

    pub(crate) fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        self.tcp().set_nodelay(nodelay)
    }

    pub(crate) fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.tcp().set_nonblocking(nonblocking)
    }

    pub(crate) fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        self.tcp().set_read_timeout(dur)
    }

    pub(crate) fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        self.tcp().set_write_timeout(dur)
    }

    pub(crate) fn shutdown_both(&self) {
        let _ = self.tcp().shutdown(Shutdown::Both);
    }

    pub(crate) fn needs_handshake(&self) -> bool {
        match self {
            Self::Plain(_) => false,
            Self::Tls(t) => t.conn.is_handshaking() || t.conn.wants_write(),
        }
    }

    /// Drives the TLS server handshake to completion on a worker thread within `timeout`,
    /// returning `Ok(())` with the underlying socket switched back to blocking mode.
    pub(crate) fn complete_handshake(&mut self, timeout: Duration) -> Result<(), ()> {
        let Self::Tls(t) = self else {
            return Ok(());
        };
        if t.sock.set_nonblocking(true).is_err() {
            return Err(());
        }
        let deadline = Instant::now() + timeout;
        loop {
            if !t.conn.is_handshaking() && !t.conn.wants_write() {
                let _ = t.sock.set_nonblocking(false);
                return Ok(());
            }
            match t.conn.complete_io(&mut t.sock) {
                Ok(_) => continue,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(());
                    }
                    let mut flags = PollFlags::empty();
                    if t.conn.wants_read() {
                        flags |= PollFlags::IN;
                    }
                    if t.conn.wants_write() {
                        flags |= PollFlags::OUT;
                    }
                    if flags.is_empty() {
                        continue;
                    }
                    let ts = Timespec {
                        tv_sec: left.as_secs() as i64,
                        tv_nsec: i64::from(left.subsec_nanos()),
                    };
                    let mut pfds = [PollFd::from_borrowed_fd(t.sock.as_fd(), flags)];
                    match poll(&mut pfds, Some(&ts)) {
                        Ok(_) => {}
                        Err(Errno::INTR) => continue,
                        Err(_) => return Err(()),
                    }
                }
                Err(_) => return Err(()),
            }
        }
    }

    /// Whether TLS has encrypted wire bytes waiting to be written to the OS socket.
    pub(crate) fn wants_write(&self) -> bool {
        match self {
            Self::Plain(_) => false,
            Self::Tls(t) => t.conn.wants_write(),
        }
    }

    /// Flushes any buffered TLS wire records on a non-blocking socket.
    /// Returns `Ok(true)` when empty, `Ok(false)` on `WouldBlock`.
    pub(crate) fn flush_nonblocking(&mut self) -> io::Result<bool> {
        let Self::Tls(t) = self else {
            return Ok(true);
        };
        while t.conn.wants_write() {
            match t.conn.write_tls(&mut t.sock) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::WriteZero,
                        "tls nonblocking write returned zero bytes",
                    ));
                }
                Ok(_) => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    return Ok(false);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    /// Non-blocking write that never duplicates plaintext across TLS `WouldBlock` retries.
    pub(crate) fn write_nonblocking(&mut self, data: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(data),
            Self::Tls(t) => {
                if !flush_tls_nonblocking(t)? {
                    return Err(io::Error::from(ErrorKind::WouldBlock));
                }
                if data.is_empty() {
                    return Ok(0);
                }
                let slice = &data[..data.len().min(TLS_WRITE_CHUNK_BYTES)];
                let n = t.conn.writer().write(slice)?;
                if n == 0 {
                    return Err(io::Error::from(ErrorKind::WouldBlock));
                }
                let _ = flush_tls_nonblocking(t)?;
                Ok(n)
            }
        }
    }

    /// Drains currently readable plaintext bytes on a non-blocking stream up to `max_bytes`.
    /// Returns `(bytes_appended, saw_eof)` on success or a fatal I/O error.
    pub(crate) fn read_nonblocking_drain(
        &mut self,
        out: &mut Vec<u8>,
        max_bytes: usize,
    ) -> io::Result<(usize, bool)> {
        let mut total = 0usize;
        let mut tmp = [0u8; 8192];
        while total < max_bytes {
            let space = (max_bytes - total).min(tmp.len());
            match self.read(&mut tmp[..space]) {
                Ok(0) => return Ok((total, true)),
                Ok(n) => {
                    out.extend_from_slice(&tmp[..n]);
                    total += n;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok((total, false)),
                Err(e) => return Err(e),
            }
        }
        Ok((total, false))
    }
}

fn flush_tls_nonblocking(t: &mut StreamOwned<ServerConnection, TcpStream>) -> io::Result<bool> {
    while t.conn.wants_write() {
        match t.conn.write_tls(&mut t.sock) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "tls nonblocking write returned zero bytes",
                ));
            }
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                return Ok(false);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

impl Read for ClientStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(t) => t.read(buf),
        }
    }
}

impl Write for ClientStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(t) => t.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(t) => t.flush(),
        }
    }
}

impl AsRawFd for ClientStream {
    fn as_raw_fd(&self) -> RawFd {
        self.tcp().as_raw_fd()
    }
}

impl AsFd for ClientStream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.tcp().as_fd()
    }
}
