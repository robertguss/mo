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

#[test]
fn high_concurrency_outbound_network_and_stale_pool_do_not_starve_blocking_io()
-> Result<(), Box<dyn Error>> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let path = std::env::temp_dir().join(format!("mo-net-reactor-{nanos}"));
    fs::create_dir(&path)?;
    let dir = TempDir(path);

    let slow_listener = TcpListener::bind(("127.0.0.1", 0))?;
    slow_listener.set_nonblocking(true)?;
    let slow_port = slow_listener.local_addr()?.port();
    let slow_server = thread::spawn(move || -> io::Result<()> {
        let mut conns = Vec::new();
        for _ in 0..40 {
            let mut sock = accept(&slow_listener)?;
            sock.set_nonblocking(false)?;
            sock.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut req = [0u8; 4];
            sock.read_exact(&mut req)?;
            assert_eq!(&req, b"ping");
            conns.push(sock);
        }
        thread::sleep(Duration::from_millis(1800));
        for mut sock in conns {
            let _ = sock.write_all(b"pong");
            let _ = sock.flush();
        }
        Ok(())
    });

    let stale_listener = TcpListener::bind(("127.0.0.1", 0))?;
    stale_listener.set_nonblocking(true)?;
    let stale_port = stale_listener.local_addr()?.port();
    let stale_server = thread::spawn(move || -> io::Result<()> {
        let mut first = accept(&stale_listener)?;
        first.set_nonblocking(false)?;
        first.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut req = [0u8; 1];
        first.read_exact(&mut req)?;
        first.write_all(b"1")?;
        first.flush()?;
        thread::sleep(Duration::from_millis(40));
        drop(first);

        let mut second = accept(&stale_listener)?;
        second.set_nonblocking(false)?;
        second.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut req2 = [0u8; 1];
        second.read_exact(&mut req2)?;
        thread::sleep(Duration::from_millis(120));
        second.write_all(b"2")?;
        second.flush()?;
        Ok(())
    });

    let source = r#"module Main
use Process

fn ignore_res[T, E](res: Result(T, E)) : Unit
  case res
    Ok(_): Unit
    Error(_): Unit
  end
end

fn main(
  network: Network,
  sql: Sqlite,
  files: Files,
  clock: Clock,
  procs: Processes,
  args: Args,
  console: Console
) : Unit
  slow_port = (args.list.get(0) or "0").to_int or stop "slow port"
  stale_port = (args.list.get(1) or "0").to_int or stop "stale port"
  local = network.allow_hosts(["127.0.0.1"])

  (done_pid, done_box) = Processes.open_mailbox[Text](procs, 64) or stop "done mb"
  (ready_pid, ready_box) = Processes.open_mailbox[Unit](procs, 64) or stop "ready mb"

  var i = 0
  while i < 40
    spawned = procs.spawn[Unit](Process.default_options(), fn(_inbox)
      case local.connect("127.0.0.1", slow_port, 5.seconds)
        Ok(conn):
          ignore_res(conn.send("ping".bytes))
          ignore_res(ready_pid.send(Unit))
          case conn.receive(4)
            Ok(b):
              if b == "pong".bytes
                ignore_res(done_pid.send("ok"))
              else
                ignore_res(done_pid.send("bad"))
              end
            Error(_): ignore_res(done_pid.send("recv-err"))
          end
        Error(_):
          ignore_res(ready_pid.send(Unit))
          ignore_res(done_pid.send("conn-err"))
      end
    end)
    case spawned
      Ok(_): Unit
      Error(_): stop "spawn slow net"
    end
    i = i + 1
  end

  var sent = 0
  while sent < 40
    case ready_box.receive(5.seconds)
      Ok(_): sent = sent + 1
      Error(_): stop "ready timeout"
    end
  end

  t0 = clock.monotonic
  db = sql.open("net_concurrent.sqlite") or stop "open db"
  ignore_res(db.run("CREATE TABLE IF NOT EXISTS t (k INTEGER)", []))
  var q = 0
  while q < 8
    ignore_res(db.run("INSERT INTO t (k) VALUES (?)", [Sqlite.Integer(q)]))
    ignore_res(files.write_bytes("f#{q}.txt", "ok".bytes))
    q = q + 1
  end
  assert clock.monotonic - t0 < 1200.milliseconds

  var ok_count = 0
  while ok_count < 40
    case done_box.receive(5.seconds)
      Ok(r): assert r == "ok"
      Error(_): stop "done timeout"
    end
    ok_count = ok_count + 1
  end

  assert local.connect("127.0.0.1", stale_port, 5.seconds) is Ok(c1)
  assert c1.send("a".bytes) == Ok(Unit)
  assert c1.receive(1) == Ok("1".bytes)
  c1.recycle
  clock.sleep(350.milliseconds)

  assert local.connect("127.0.0.1", stale_port, 5.seconds) is Ok(c2)
  assert c2.send("b".bytes) == Ok(Unit)
  assert c2.receive(1) == Ok("2".bytes)
  c2.recycle

  done_box.close
  ready_box.close
  console.print("OUTBOUND_OK")
end
"#;
    fs::write(dir.0.join("main.mo"), source)?;

    let output = Command::new(env!("CARGO_BIN_EXE_mo"))
        .current_dir(&dir.0)
        .args(["run", "main.mo"])
        .arg(slow_port.to_string())
        .arg(stale_port.to_string())
        .output()?;

    assert!(
        output.status.success(),
        "mo run failed: {}\nstdout: {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    let slow_res = slow_server.join().map_err(|_| "slow server panicked")?;
    let stale_res = stale_server.join().map_err(|_| "stale server panicked")?;
    assert_eq!(output.stdout, b"OUTBOUND_OK\n");
    slow_res?;
    stale_res?;
    Ok(())
}
