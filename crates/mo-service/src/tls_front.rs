use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mo_def::limits::{MO_LIMIT_API_TLS_CONNS, MO_LIMIT_API_TLS_HANDSHAKE_US};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustls::{ServerConfig, ServerConnection};

pub(crate) struct TlsFront {
    config: Arc<ServerConfig>,
    pairs: TcpListener,
    open: Arc<AtomicU64>,
}

impl TlsFront {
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
        let pairs = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| e.to_string())?;
        Ok(Self {
            config: Arc::new(config),
            pairs,
            open: Arc::default(),
        })
    }

    pub(crate) fn accept(&self, client: TcpStream) -> Option<TcpStream> {
        if self.open.load(Ordering::Relaxed) >= MO_LIMIT_API_TLS_CONNS {
            return None;
        }
        let near = TcpStream::connect(self.pairs.local_addr().ok()?).ok()?;
        let near_addr = near.local_addr().ok()?;
        let _ = near.set_nodelay(true);
        let far = loop {
            let (far, from) = self.pairs.accept().ok()?;
            if from == near_addr {
                let _ = far.set_nodelay(true);
                break far;
            }
        };
        let mut tls = ServerConnection::new(Arc::clone(&self.config)).ok()?;
        tls.set_buffer_limit(Some(64 << 10));
        let open = Arc::clone(&self.open);
        self.open.fetch_add(1, Ordering::Relaxed);
        let spawned = std::thread::Builder::new()
            .name("mo-api-tls".to_string())
            .stack_size(256 << 10)
            .spawn(move || {
                let _ = pump(tls, client, near);
                open.fetch_sub(1, Ordering::Relaxed);
            });
        if spawned.is_err() {
            self.open.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        Some(far)
    }
}

fn would_block(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

fn pump(
    mut tls: ServerConnection,
    mut client: TcpStream,
    mut plain: TcpStream,
) -> std::io::Result<()> {
    client.set_nonblocking(true)?;
    plain.set_nonblocking(true)?;
    let deadline = Instant::now() + Duration::from_micros(MO_LIMIT_API_TLS_HANDSHAKE_US);
    let mut to_plain: Vec<u8> = Vec::new();
    let mut to_client: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 16 << 10];
    let mut plain_done = false;
    loop {
        if !to_client.is_empty() {
            let n = tls.writer().write(&to_client)?;
            to_client.drain(..n);
        }
        while tls.wants_write() {
            match tls.write_tls(&mut client) {
                Ok(_) => {}
                Err(e) if would_block(&e) => break,
                Err(e) => return Err(e),
            }
        }
        while !to_plain.is_empty() {
            match plain.write(&to_plain) {
                Ok(n) => drop(to_plain.drain(..n)),
                Err(e) if would_block(&e) => break,
                Err(e) => return Err(e),
            }
        }
        if plain_done && to_client.is_empty() && !tls.wants_write() {
            return Ok(());
        }
        let handshaking = tls.is_handshaking();
        let left = deadline.saturating_duration_since(Instant::now());
        if handshaking && left.is_zero() {
            return Ok(());
        }
        let mut client_wants = PollFlags::empty();
        if to_plain.is_empty() && tls.wants_read() {
            client_wants |= PollFlags::IN;
        }
        if tls.wants_write() {
            client_wants |= PollFlags::OUT;
        }
        let mut plain_wants = PollFlags::empty();
        if to_client.is_empty() && !plain_done && !handshaking {
            plain_wants |= PollFlags::IN;
        }
        if !to_plain.is_empty() {
            plain_wants |= PollFlags::OUT;
        }
        if client_wants.is_empty() && plain_wants.is_empty() {
            return Ok(());
        }
        let wait = Timespec {
            tv_sec: left.as_secs() as i64,
            tv_nsec: i64::from(left.subsec_nanos()),
        };
        let (client_ready, plain_ready) = {
            let mut fds = [
                PollFd::from_borrowed_fd(client.as_fd(), client_wants),
                PollFd::from_borrowed_fd(plain.as_fd(), plain_wants),
            ];
            match poll(&mut fds, handshaking.then_some(&wait)) {
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
            (!fds[0].revents().is_empty(), !fds[1].revents().is_empty())
        };
        if client_ready && to_plain.is_empty() {
            match tls.read_tls(&mut client) {
                Ok(0) => return Ok(()),
                Ok(_) => {
                    if tls.process_new_packets().is_err() {
                        let _ = tls.write_tls(&mut client);
                        return Ok(());
                    }
                    loop {
                        match tls.reader().read(&mut buf) {
                            Ok(0) => return Ok(()),
                            Ok(n) => to_plain.extend_from_slice(&buf[..n]),
                            Err(e) if would_block(&e) => break,
                            Err(e) => return Err(e),
                        }
                    }
                }
                Err(e) if would_block(&e) => {}
                Err(e) => return Err(e),
            }
        }
        if plain_ready && to_client.is_empty() && !plain_done {
            match plain.read(&mut buf) {
                Ok(0) => {
                    plain_done = true;
                    tls.send_close_notify();
                }
                Ok(n) => to_client.extend_from_slice(&buf[..n]),
                Err(e) if would_block(&e) => {}
                Err(e) => return Err(e),
            }
        }
    }
}
