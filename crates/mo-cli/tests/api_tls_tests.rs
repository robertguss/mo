#![forbid(unsafe_code)]
#![cfg(unix)]

mod support;

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

const PROGRAM: &str = r#"module Main
use Api

api
  get "/hello" hello
  get "/events" events
  post "/say" say
end

fn hello() : Api.Response
  Api.text_response(200, "hello over tls")
end

fn events() : Api.Response
  Api.sse_stream(["news"], [(None, "first")])
end

fn say() : Api.Response
  Api.text_response(200, "said").with_sse_publish("news", None, "second")
end
"#;

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = support::stop_server(&mut self.0);
    }
}

fn scratch() -> Result<(PathBuf, CertificateDer<'static>), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("mo-tls-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("data"))?;
    fs::write(dir.join("main.mo"), PROGRAM)?;
    let ca_key = KeyPair::generate()?;
    let mut ca_params = CertificateParams::new(Vec::new())?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key)?;
    let issuer = Issuer::from_params(&ca_params, &ca_key);
    let leaf_key = KeyPair::generate()?;
    let leaf =
        CertificateParams::new(vec!["localhost".to_string()])?.signed_by(&leaf_key, &issuer)?;
    fs::write(dir.join("cert.pem"), leaf.pem())?;
    fs::write(dir.join("key.pem"), leaf_key.serialize_pem())?;
    Ok((dir, ca.der().clone()))
}

fn serve(dir: &Path) -> Result<(Server, u16), Box<dyn Error>> {
    let child = Command::new(env!("CARGO_BIN_EXE_mo"))
        .args(["serve", "main.mo", "--data", "data", "--port", "0"])
        .args(["--ready-file", "ready.json"])
        .args(["--tls-cert", "cert.pem", "--tls-key", "key.pem"])
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let server = Server(child);
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(dir.join("ready.json"))
            && let Some(at) = raw.find("\"port\":")
        {
            assert!(raw.contains("\"url\":\"https://"), "{raw}");
            let digits: String = raw[at + 7..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            return Ok((server, digits.parse()?));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err("mo serve did not become ready".into())
}

type Tls = StreamOwned<ClientConnection, TcpStream>;

fn connect(port: u16, ca: &CertificateDer<'static>) -> Result<Tls, Box<dyn Error>> {
    let mut roots = RootCertStore::empty();
    roots.add(ca.clone())?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tcp = TcpStream::connect(("127.0.0.1", port))?;
    tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
    let name = ServerName::try_from("localhost")?;
    Ok(StreamOwned::new(
        ClientConnection::new(Arc::new(config), name)?,
        tcp,
    ))
}

fn read_until(tls: &mut Tls, wanted: &str) -> Result<String, Box<dyn Error>> {
    let mut seen = String::new();
    let mut buf = [0u8; 4096];
    while !seen.contains(wanted) {
        let n = tls.read(&mut buf)?;
        if n == 0 {
            return Err(format!("the stream ended before {wanted:?}: {seen}").into());
        }
        seen.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    Ok(seen)
}

#[test]
fn an_api_serves_requests_keep_alive_and_live_events_over_tls() -> Result<(), Box<dyn Error>> {
    let (dir, ca) = scratch()?;
    let (_server, port) = serve(&dir)?;

    let mut requests = connect(port, &ca)?;
    for _ in 0..2 {
        write!(requests, "GET /hello HTTP/1.1\r\nHost: localhost\r\n\r\n")?;
        let reply = read_until(&mut requests, "hello over tls")?;
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    }

    let mut events = connect(port, &ca)?;
    write!(events, "GET /events HTTP/1.1\r\nHost: localhost\r\n\r\n")?;
    read_until(&mut events, "data: first")?;
    write!(
        requests,
        "POST /say HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
    )?;
    read_until(&mut requests, "said")?;
    read_until(&mut events, "data: second")?;

    let mut plain = TcpStream::connect(("127.0.0.1", port))?;
    plain.set_read_timeout(Some(Duration::from_secs(10)))?;
    write!(plain, "GET /hello HTTP/1.1\r\nHost: localhost\r\n\r\n")?;
    let mut answer = Vec::new();
    let _ = plain.read_to_end(&mut answer);
    assert!(
        !String::from_utf8_lossy(&answer).contains("hello over tls"),
        "the TLS port answered a request sent in the clear"
    );

    let mo = |arguments: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_mo"))
            .args(["serve", "main.mo", "--data", "data", "--port", "0"])
            .args(arguments)
            .current_dir(&dir)
            .output()
    };
    let half = mo(&["--tls-cert", "cert.pem"])?;
    assert_eq!(half.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&half.stderr).contains("give --tls-cert and --tls-key together"),
        "{}",
        String::from_utf8_lossy(&half.stderr)
    );
    let swapped = mo(&["--tls-cert", "key.pem", "--tls-key", "cert.pem"])?;
    assert_eq!(swapped.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&swapped.stderr)
            .contains("mo serve can't use the TLS certificate or key"),
        "{}",
        String::from_utf8_lossy(&swapped.stderr)
    );
    Ok(())
}
