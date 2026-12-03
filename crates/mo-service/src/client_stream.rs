#![forbid(unsafe_code)]

//! Native TLS and plaintext socket stream wrapper (`ClientStream`).
//!
//! Accepts raw TCP connections on the listener thread preserving true peer IP, runs
//! nonblocking `rustls` handshakes before dispatch to workers,
//! and provides safe non-blocking read/write helpers for poll-based HTTP, SSE, and WebSocket pools.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rustix::event::PollFlags;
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

    /// Wraps an accepted TCP connection for nonblocking handshake on the listener thread.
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

    pub(crate) fn shutdown_both(&mut self) {
        self.close_notify();
        let _ = self.tcp().shutdown(Shutdown::Both);
    }

    pub(crate) fn needs_handshake(&self) -> bool {
        match self {
            Self::Plain(_) => false,
            Self::Tls(t) => t.conn.is_handshaking() || t.conn.wants_write(),
        }
    }

    pub(crate) fn handshake_interest(&self) -> PollFlags {
        let mut interests = PollFlags::empty();
        if let Self::Tls(t) = self {
            if t.conn.wants_read() {
                interests |= PollFlags::IN;
            }
            if t.conn.wants_write() {
                interests |= PollFlags::OUT;
            }
        }
        interests
    }

    pub(crate) fn advance_handshake(&mut self) -> io::Result<bool> {
        if let Self::Tls(t) = self {
            match t.conn.complete_io(&mut t.sock) {
                Ok(_) => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(!self.needs_handshake())
    }

    /// `poll` sees ciphertext at the socket, not plaintext already buffered by rustls.
    pub(crate) fn has_plaintext(&mut self) -> bool {
        match self {
            Self::Plain(_) => false,
            Self::Tls(t) => t
                .conn
                .reader()
                .into_first_chunk()
                .is_ok_and(|bytes| !bytes.is_empty()),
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
        flush_tls_nonblocking(t)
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
                Err(_) if total != 0 => return Ok((total, true)),
                Err(e) => return Err(e),
            }
        }
        Ok((total, false))
    }
}

impl ClientStream {
    fn close_notify(&mut self) {
        if let Self::Tls(t) = self
            && !t.conn.is_handshaking()
            && t.sock.set_nonblocking(true).is_ok()
        {
            t.conn.send_close_notify();
            let _ = flush_tls_nonblocking(t);
        }
    }
}

impl Drop for ClientStream {
    fn drop(&mut self) {
        self.close_notify();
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
