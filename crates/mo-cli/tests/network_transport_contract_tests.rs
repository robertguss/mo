#![forbid(unsafe_code)]
#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{self, Command};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn accept(listener: &TcpListener) -> io::Result<TcpStream> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match listener.accept() {
            Ok((stream, _)) => return Ok(stream),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
}

fn serve_connections(listener: TcpListener, config: Arc<ServerConfig>) -> io::Result<()> {
    for clean_close in [true, false] {
        let stream = accept(&listener)?;
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(8)))?;
        stream.set_write_timeout(Some(Duration::from_secs(8)))?;
        let conn = ServerConnection::new(Arc::clone(&config)).map_err(io::Error::other)?;
        let mut tls = StreamOwned::new(conn, stream);
        let mut marker = [0; 1];
        tls.read_exact(&mut marker)?;
        assert_eq!(&marker, b"?");
        tls.write_all(b"!")?;
        tls.flush()?;
        if clean_close {
            tls.conn.send_close_notify();
            tls.flush()?;
        }
    }
    Ok(())
}

#[test]
fn tls_connection_recovers_after_idle_timeout_and_distinguishes_peer_closes()
-> Result<(), Box<dyn Error>> {
    let path = std::env::temp_dir().join(format!("mo-network-transport-{}", process::id()));
    fs::create_dir(&path)?;
    let dir = TempDir(path);
    let ca_key = KeyPair::generate()?;
    let mut ca_params = CertificateParams::new(Vec::new())?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key)?;
    let issuer = Issuer::from_params(&ca_params, &ca_key);
    let leaf_key = KeyPair::generate()?;
    let leaf =
        CertificateParams::new(vec!["127.0.0.1".to_string()])?.signed_by(&leaf_key, &issuer)?;
    fs::write(dir.0.join("ca.pem"), ca.pem())?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            leaf_key.serialize_der().try_into()?,
        )?;

    fs::write(
        dir.0.join("main.mo"),
        r#"module Main

fn exchange(conn: Connection) : Unit
  assert conn.send("?".bytes) == Ok(Unit)
  assert conn.receive(1) == Ok("!".bytes)
end

fn main(network: Network, args: Args, console: Console) : Unit
  port_text = args.list.first or stop "missing port"
  port = port_text.to_int or stop "invalid port"
  local = network.allow_hosts(["127.0.0.1"])
  assert local.connect_secure("127.0.0.1", port, 5.seconds) is Ok(first)
  assert first.set_timeouts(5.seconds, Some(-1.millisecond)) == Error(Network.TimedOut)
  assert first.set_timeouts(0.milliseconds, None) == Error(Network.TimedOut)
  assert first.set_timeouts(100.milliseconds, None) == Ok(Unit)
  assert first.receive(1) == Error(Network.TimedOut)
  assert first.set_timeouts(5.seconds, None) == Ok(Unit)
  exchange(first)
  assert first.receive(1) == Ok(Bytes.empty)

  assert local.connect_secure("127.0.0.1", port, 5.seconds) is Ok(second)
  exchange(second)
  assert second.receive(1) == Error(Network.Closed)
  console.print("TLS stream lifecycle ok")
end
"#,
    )?;

    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let peer = thread::spawn(move || serve_connections(listener, Arc::new(config)));
    let output = Command::new(env!("CARGO_BIN_EXE_mo"))
        .current_dir(&dir.0)
        .env("SSL_CERT_FILE", dir.0.join("ca.pem"))
        .env_remove("SSL_CERT_DIR")
        .args(["run", "main.mo"])
        .arg(port.to_string())
        .output();
    let peer_result = peer.join().map_err(|_| "TLS fixture panicked");
    let output = output?;
    assert!(
        output.status.success(),
        "mo run failed: {}\nlocal TLS peer: {peer_result:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"TLS stream lifecycle ok\n");
    peer_result??;
    Ok(())
}
