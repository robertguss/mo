#![forbid(unsafe_code)]
#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

fn mo_bin() -> &'static str {
    env!("CARGO_BIN_EXE_mo")
}

struct ServerGuard {
    child: Child,
    dir: PathBuf,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn temp_dir(prefix: &str) -> Result<PathBuf, Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("mo-s12-{prefix}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn wait_ready_port(ready_file: &Path, child: &mut Child) -> Result<u16, Box<dyn Error>> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            let mut err_txt = String::new();
            if let Some(mut se) = child.stderr.take() {
                let _ = se.read_to_string(&mut err_txt);
            }
            return Err(format!("mo serve exited early: {status}\n{err_txt}").into());
        }
        if let Ok(raw) = fs::read_to_string(ready_file)
            && let Some(at) = raw.find("\"port\":")
        {
            let digits: String = raw[at + 7..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if !digits.is_empty() {
                return Ok(digits.parse()?);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err("timed out waiting for mo serve ready file".into())
}

fn http_raw(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Result<(u16, String, Vec<u8>), Box<dyn Error>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    if let Some(b) = body {
        stream.write_all(b)?;
    }
    stream.flush()?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| format!("malformed HTTP response: {}", String::from_utf8_lossy(&raw)))?;
    let head = String::from_utf8_lossy(&raw[..sep]).into_owned();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .ok_or("missing status")?
        .parse()?;
    Ok((status, head, raw[sep + 4..].to_vec()))
}

fn admin_request(
    sock: &Path,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> Result<(u16, String), Box<dyn Error>> {
    let mut stream = UnixStream::connect(sock)?;
    stream.set_read_timeout(Some(Duration::from_secs(20)))?;
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    if let Some(b) = body {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            b.len()
        ));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    if let Some(b) = body {
        stream.write_all(b)?;
    }
    stream.flush()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed admin response")?;
    let head = String::from_utf8_lossy(&raw[..sep]).into_owned();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .ok_or("missing status")?
        .parse()?;
    Ok((status, String::from_utf8(raw[sep + 4..].to_vec())?))
}

fn read_http_head_and_body<S: Read>(
    stream: &mut S,
) -> Result<(u16, String, Vec<u8>), Box<dyn Error>> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte)? == 0 {
            return Err("unexpected EOF reading HTTP header".into());
        }
        buf.push(byte[0]);
    }
    let head = String::from_utf8(buf)?;
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .ok_or("missing HTTP status")?
        .parse()?;
    let mut content_len = 0usize;
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse()?;
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        stream.read_exact(&mut body)?;
    }
    Ok((status, head, body))
}

fn ws_send_frame<S: Write>(
    stream: &mut S,
    first: u8,
    payload: &[u8],
) -> Result<(), Box<dyn Error>> {
    let mask = [0x11u8, 0x22, 0x33, 0x44];
    let mut wire = vec![first];
    if payload.len() <= 125 {
        wire.push(0x80 | payload.len() as u8);
    } else if payload.len() <= 65535 {
        wire.push(0x80 | 126);
        wire.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        wire.push(0x80 | 127);
        wire.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    wire.extend_from_slice(&mask);
    wire.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
    stream.write_all(&wire)?;
    stream.flush()?;
    Ok(())
}

fn ws_read_frame<S: Read>(stream: &mut S) -> Result<(u8, Vec<u8>), Box<dyn Error>> {
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr)?;
    let len = match hdr[1] & 0x7f {
        126 => {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext)?;
            u16::from_be_bytes(ext) as usize
        }
        127 => {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext)?;
            u64::from_be_bytes(ext) as usize
        }
        n => n as usize,
    };
    let mut body = vec![0u8; len];
    if len > 0 {
        stream.read_exact(&mut body)?;
    }
    Ok((hdr[0], body))
}

const WS_UPGRADE_HDR: &str = "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";

fn ws_handshake<S: Read + Write>(
    stream: &mut S,
    host: &str,
    target: &str,
    extra: &str,
) -> Result<String, Box<dyn Error>> {
    write!(
        stream,
        "GET {target} HTTP/1.1\r\nHost: {host}\r\n{WS_UPGRADE_HDR}{extra}\r\n"
    )?;
    stream.flush()?;
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut b)? == 0 {
            return Err("EOF during ws handshake".into());
        }
        head.push(b[0]);
    }
    Ok(String::from_utf8(head)?)
}

fn tls_connect(
    port: u16,
    ca: &CertificateDer<'static>,
) -> Result<StreamOwned<ClientConnection, TcpStream>, Box<dyn Error>> {
    let mut roots = RootCertStore::empty();
    roots.add(ca.clone())?;
    let cfg = Arc::new(
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let tcp = TcpStream::connect(("127.0.0.1", port))?;
    tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
    let conn = ClientConnection::new(cfg, ServerName::try_from("localhost")?)?;
    Ok(StreamOwned::new(conn, tcp))
}

fn extract_json_uint(raw: &str, field: &str) -> Result<usize, Box<dyn Error>> {
    let needle = format!("\"{field}\":");
    let idx = raw
        .find(&needle)
        .ok_or_else(|| format!("missing {field} in {raw}"))?;
    let digits: String = raw[idx + needle.len()..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    Ok(digits.parse()?)
}

fn wait_for_writes(
    child: &mut Child,
    committed: &AtomicU64,
    failed: &AtomicBool,
    target: u64,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while committed.load(Ordering::Relaxed) < target {
        if let Some(status) = child.try_wait()? {
            return Err(format!("server exited before {target} writes: {status}").into());
        }
        if failed.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return Err(format!(
                "wanted {target} writes, saw {}",
                committed.load(Ordering::Relaxed)
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[test]
fn watch_recovers_when_a_new_dependency_manifest_is_repaired() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("watch-package")?;
    let root = dir.join("app");
    let data = dir.join("data");
    let ready = dir.join("ready.json");
    let log = dir.join("stderr.log");
    fs::create_dir_all(&data)?;
    fs::create_dir_all(root.join("old"))?;
    fs::create_dir_all(root.join("new"))?;
    for (folder, version) in [("old", "one"), ("new", "two")] {
        fs::write(
            root.join(folder).join("version.mo"),
            format!("module Version\nexpose label\nfn label() : Text\n  \"{version}\"\nend\n"),
        )?;
    }
    let project = |folder| format!("[dependencies]\nversion = {{ path = \"./{folder}\" }}\n");
    let manifest = root.join("mo.toml");
    let new_manifest = root.join("new/mo.toml");
    fs::write(&manifest, project("old"))?;
    fs::write(&new_manifest, "[not-a-section]\n")?;
    let main = root.join("main.mo");
    fs::write(
        &main,
        "module Main\nuse Version\napi\n  port 0\n  get \"/version\" version\nend\nfn version() : Text\n  Version.label()\nend\n",
    )?;
    let child = Command::new(mo_bin())
        .arg("serve")
        .arg(&main)
        .args(["--port", "0", "--watch", "--data"])
        .arg(&data)
        .arg("--ready-file")
        .arg(&ready)
        .args(if cfg!(target_os = "linux") {
            None
        } else {
            Some("--unconfined")
        })
        .stdout(Stdio::null())
        .stderr(fs::File::create(&log)?)
        .spawn()?;
    let mut guard = ServerGuard { child, dir };
    let port = wait_ready_port(&ready, &mut guard.child)?;
    let version = || -> Result<Vec<u8>, Box<dyn Error>> {
        let (status, _, body) = http_raw(port, "GET", "/version", &[], None)?;
        assert_eq!(status, 200);
        Ok(body)
    };
    assert_eq!(version()?, b"\"one\"");
    fs::write(manifest, project("new"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fs::read_to_string(&log)?.contains("error E1110") {
        assert!(Instant::now() < deadline, "{}", fs::read_to_string(&log)?);
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(version()?, b"\"one\"");
    fs::write(new_manifest, "[package]\nname = \"version\"\n")?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while version()? != b"\"two\"" {
        assert!(Instant::now() < deadline, "{}", fs::read_to_string(&log)?);
        std::thread::sleep(Duration::from_millis(30));
    }
    Ok(())
}

#[test]
fn hot_reload_quiesces_adopts_migrates_and_rolls_back_without_lost_writes()
-> Result<(), Box<dyn Error>> {
    let dir = temp_dir("quiesce-reload")?;
    let data = dir.join("data");
    let v1_dir = dir.join("src");
    let push_dir = dir.join("push");
    fs::create_dir_all(&data)?;
    fs::create_dir_all(&v1_dir)?;
    fs::create_dir_all(&push_dir)?;

    let disk_v1 = r##"module DiskMod
expose DiskCounter, DiskState(..), inc_disk, peek_disk

struct DiskState
  total: Int
end

durable actor DiskCounter
  state DiskState = DiskState(total: 0)
  calls inc_disk, peek_disk
end

fn inc_disk(s: DiskState, _now: Time) : (DiskState, Int)
  n = s.total + 1
  (DiskState(total: n), n)
end

fn peek_disk(s: DiskState, _now: Time) : Int
  s.total
end
"##;

    let main_v1 = r##"module Main
use DiskMod{DiskCounter}

struct MemState
  total: Int
  note: Text
end

actor MemCounter
  state MemState = MemState(total: 0, note: "v1")
  calls inc_mem, peek_mem, set_note
end

fn inc_mem(s: MemState, _now: Time) : (MemState, Int)
  n = s.total + 1
  (MemState(total: n, note: s.note), n)
end

fn peek_mem(s: MemState, _now: Time) : Text
  "#{s.total}:#{s.note}"
end

fn set_note(s: MemState, _now: Time, msg: Text) : (MemState, Unit)
  (MemState(total: s.total, note: msg), Unit)
end

api
  port 0
  actor disk: DiskCounter
  actor mem: MemCounter
  post "/inc" do_inc
  get "/counts" do_counts
  get "/version" do_version
end

fn do_inc(disk: DiskCounter, mem: MemCounter) : Text
  d = disk.inc_disk
  m = mem.inc_mem
  "#{d}:#{m}"
end

fn do_counts(disk: DiskCounter, mem: MemCounter) : Text
  "#{disk.peek_disk}:#{mem.peek_mem}"
end

fn do_version() : Text
  "v1"
end
"##;

    fs::write(v1_dir.join("disk-mod.mo"), disk_v1)?;
    let main_path = v1_dir.join("main.mo");
    fs::write(&main_path, main_v1)?;

    // Part A: `--watch` automatic quiescent hot-reload under concurrent actor-write load.
    let watch_data = dir.join("watch-data");
    let watch_src = dir.join("watch-src");
    fs::create_dir_all(&watch_data)?;
    fs::create_dir_all(&watch_src)?;
    fs::write(watch_src.join("disk-mod.mo"), disk_v1)?;
    let watch_main = watch_src.join("main.mo");
    fs::write(&watch_main, main_v1)?;
    let watch_ready = dir.join("watch-ready.json");
    let watch_err_log = dir.join("watch-stderr.log");
    let watch_err_file = fs::File::create(&watch_err_log)?;
    let watch_child = Command::new(mo_bin())
        .args(["serve"])
        .arg(&watch_main)
        .args(["--data"])
        .arg(&watch_data)
        .args(["--port", "0", "--workers", "2", "--watch"])
        .args(if cfg!(target_os = "linux") {
            None
        } else {
            Some("--unconfined")
        })
        .args(["--ready-file"])
        .arg(&watch_ready)
        .stdout(Stdio::null())
        .stderr(Stdio::from(watch_err_file))
        .spawn()?;
    let mut watch_guard = ServerGuard {
        child: watch_child,
        dir: watch_data.clone(),
    };
    let watch_port = wait_ready_port(&watch_ready, &mut watch_guard.child)?;
    let w_run = Arc::new(AtomicBool::new(true));
    let w_commits = Arc::new(AtomicU64::new(0));
    let w_err = Arc::new(AtomicBool::new(false));
    let mut w_threads = Vec::new();
    for _ in 0..2 {
        let stop = Arc::clone(&w_run);
        let cnt = Arc::clone(&w_commits);
        let err_flag = Arc::clone(&w_err);
        w_threads.push(std::thread::spawn(move || {
            while stop.load(Ordering::Relaxed) {
                match http_raw(watch_port, "POST", "/inc", &[], Some(b"")) {
                    Ok((200, _, _)) => {
                        cnt.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {
                        err_flag.store(true, Ordering::Relaxed);
                    }
                }
            }
        }));
    }
    wait_for_writes(&mut watch_guard.child, &w_commits, &w_err, 15)?;
    let watch_tmp = watch_src.join("main.mo.tmp");
    let main_v1b = main_v1.replace("  \"v1\"", "  \"v1b\"");
    fs::write(&watch_tmp, &main_v1b)?;
    fs::rename(&watch_tmp, &watch_main)?;
    let watch_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (v_st, _, v_body) = http_raw(watch_port, "GET", "/version", &[], None)?;
        if v_st == 200 && v_body == b"\"v1b\"" {
            break;
        }
        assert!(
            Instant::now() < watch_deadline,
            "--watch did not hot-reload to v1b: {}",
            fs::read_to_string(&watch_err_log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    w_run.store(false, Ordering::Relaxed);
    for h in w_threads {
        h.join().map_err(|_| "watch load thread panicked")?;
    }
    assert!(
        !w_err.load(Ordering::Relaxed),
        "--watch concurrent HTTP load failed"
    );
    let w_total = w_commits.load(Ordering::Relaxed);
    let (wc_st, _, wc_body) = http_raw(watch_port, "GET", "/counts", &[], None)?;
    assert_eq!(wc_st, 200);
    assert_eq!(
        String::from_utf8(wc_body)?,
        format!("\"{w_total}:{w_total}:v1\"")
    );
    drop(watch_guard);

    // Part B: `--admin-socket` explicit `POST /reload` + failed `every start` rollback + live `mo push --migrate`
    let ready_file = dir.join("ready.json");
    let admin_sock = dir.join("admin.sock");
    let serve_err_log = dir.join("serve-stderr.log");
    let serve_err_file = fs::File::create(&serve_err_log)?;
    let child = Command::new(mo_bin())
        .args(["serve"])
        .arg(&main_path)
        .args(["--data"])
        .arg(&data)
        .args(["--port", "0", "--workers", "4"])
        .args(if cfg!(target_os = "linux") {
            None
        } else {
            Some("--unconfined")
        })
        .args(["--ready-file"])
        .arg(&ready_file)
        .args(["--admin-socket"])
        .arg(&admin_sock)
        .stdout(Stdio::null())
        .stderr(Stdio::from(serve_err_file))
        .spawn()?;
    let mut guard = ServerGuard {
        child,
        dir: dir.clone(),
    };
    let port = wait_ready_port(&ready_file, &mut guard.child)?;

    let running = Arc::new(AtomicBool::new(true));
    let committed = Arc::new(AtomicU64::new(0));
    let worker_err = Arc::new(AtomicBool::new(false));
    let mut load_threads = Vec::new();
    for _ in 0..4 {
        let stop = Arc::clone(&running);
        let cnt = Arc::clone(&committed);
        let err_flag = Arc::clone(&worker_err);
        load_threads.push(std::thread::spawn(move || {
            while stop.load(Ordering::Relaxed) {
                match http_raw(port, "POST", "/inc", &[], Some(b"")) {
                    Ok((200, _, _)) => {
                        cnt.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {
                        err_flag.store(true, Ordering::Relaxed);
                    }
                }
            }
        }));
    }

    // Let concurrent load establish active writes before Phase B hot-reload.
    wait_for_writes(&mut guard.child, &committed, &worker_err, 25)?;

    // 1. Explicit --admin-socket POST /reload (with `every start` job + direct actor adoption)
    let tmp_main = v1_dir.join("main.mo.tmp");
    let main_v2 = main_v1
        .replace(
            "  get \"/version\" do_version\nend",
            "  job \"boot_v2\" run_boot every start\n  get \"/version\" do_version\nend",
        )
        .replace("  \"v1\"", "  \"v2\"")
        .replace(
            "fn do_version() : Text",
            "fn run_boot(_payload: Bytes, mem: MemCounter) : Result(Unit, Text)\n  mem.set_note(\"booted-v2\")\n  Ok(Unit)\nend\n\nfn do_version() : Text",
        );
    fs::write(&tmp_main, &main_v2)?;
    fs::rename(&tmp_main, &main_path)?;

    let reload_body = format!("{{\"entry_file\":{:?}}}", main_path.to_str().ok_or("utf8")?);
    let (r_st, r_body) =
        admin_request(&admin_sock, "POST", "/reload", Some(reload_body.as_bytes()))?;
    assert_eq!(r_st, 200, "admin reload failed: {r_body}");
    assert!(r_body.contains("\"ok\":true"), "{r_body}");
    let (v_st, _, v_body) = http_raw(port, "GET", "/version", &[], None)?;
    assert_eq!(v_st, 200);
    assert_eq!(String::from_utf8(v_body)?, "\"v2\"");

    // 2. Failing `every start` hook rolls back cleanly to v2 without losing writes
    let main_bad = main_v2.replace(
        "  mem.set_note(\"booted-v2\")\n  Ok(Unit)",
        "  mem.set_note(\"should-rollback\")\n  Error(\"bad start hook\")",
    );
    fs::write(&tmp_main, &main_bad)?;
    fs::rename(&tmp_main, &main_path)?;
    let (bad_st, bad_body) =
        admin_request(&admin_sock, "POST", "/reload", Some(reload_body.as_bytes()))?;
    assert_eq!(
        bad_st, 400,
        "expected failing start hook rollback: {bad_body}"
    );
    assert!(bad_body.contains("\"ok\":false"), "{bad_body}");
    assert!(bad_body.contains("bad start hook"), "{bad_body}");
    let (status, _, counts) = http_raw(port, "GET", "/counts", &[], None)?;
    assert_eq!(status, 200);
    let counts = String::from_utf8(counts)?;
    assert!(counts.ends_with(":booted-v2\""), "{counts}");

    // 3. Live `mo push --migrate` changing `DiskState` schema (`UpgradeOld`) under concurrent load.
    let disk_v3 = r##"module DiskMod
expose DiskCounter, DiskState(..), inc_disk, peek_disk, migrate_disk
use UpgradeOld

struct DiskState
  total: Int
  label: Text
end

durable actor DiskCounter
  state DiskState = DiskState(total: 0, label: "v3")
  calls inc_disk, peek_disk
end

fn inc_disk(s: DiskState, _now: Time) : (DiskState, Int)
  n = s.total + 1
  (DiskState(total: n, label: s.label), n)
end

fn peek_disk(s: DiskState, _now: Time) : Text
  "#{s.total}:#{s.label}"
end

fn migrate_disk(old: UpgradeOld.DiskState) : DiskState
  DiskState(total: old.total, label: "migrated-v3")
end
"##;
    let main_v3 = main_v2.replace("  \"v2\"", "  \"v3\"");
    fs::write(push_dir.join("disk-mod.mo"), disk_v3)?;
    fs::write(push_dir.join("main.mo"), &main_v3)?;
    let push = Command::new(mo_bin())
        .args(["push"])
        .arg(push_dir.join("main.mo"))
        .args(["--admin-socket"])
        .arg(&admin_sock)
        .args(["--migrate", "DiskMod.migrate_disk", "--json"])
        .output()?;
    let push_out = String::from_utf8(push.stdout)?;
    if !push.status.success() {
        running.store(false, Ordering::Relaxed);
        let _ = guard.child.kill();
        let _ = guard.child.wait();
        let srv_err = fs::read_to_string(&serve_err_log).unwrap_or_default();
        return Err(format!(
            "live push failed: {push_out}\npush_err: {}\nsrv_stderr:\n{srv_err}",
            String::from_utf8_lossy(&push.stderr)
        )
        .into());
    }
    assert!(push_out.contains("\"status\":\"accepted\""), "{push_out}");

    let before_stop = committed.load(Ordering::Relaxed);
    wait_for_writes(&mut guard.child, &committed, &worker_err, before_stop + 20)?;
    running.store(false, Ordering::Relaxed);
    for h in load_threads {
        h.join().map_err(|_| "load thread panicked")?;
    }
    assert!(
        !worker_err.load(Ordering::Relaxed),
        "at least one HTTP POST /inc failed or hit SQLite lock collision during concurrent hot-reload"
    );

    let total_commits = committed.load(Ordering::Relaxed);
    let (c_st, _, c_body) = http_raw(port, "GET", "/counts", &[], None)?;
    assert_eq!(c_st, 200);
    let counts_text = String::from_utf8(c_body)?;
    let expected = format!("\"{total_commits}:migrated-v3:{total_commits}:booted-v2\"");
    assert_eq!(
        counts_text, expected,
        "lost writes or bad state after reload/push/rollback"
    );
    Ok(())
}

#[test]
fn forged_x_mo_headers_never_trigger_effects() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("forged-headers")?;
    let data = dir.join("data");
    fs::create_dir_all(&data)?;
    let main_mo = dir.join("main.mo");
    fs::write(
        &main_mo,
        r##"module Main
use Api

struct SecretState
  ran: Int
end

actor SecretLog
  state SecretState = SecretState(ran: 0)
  calls mark, get_ran
end

fn mark(s: SecretState, _now: Time) : (SecretState, Unit)
  (SecretState(ran: s.ran + 1), Unit)
end

fn get_ran(s: SecretState, _now: Time) : Int
  s.ran
end

api
  port 0
  actor log: SecretLog
  job "secret" run_secret
  get "/sse" sse_ep
  post "/forged-pub" forged_pub
  get "/forged-sub" forged_sub
  get "/forged-ws" forged_ws
  post "/ws-target" ws_target
  get "/secret-ran" check_secret
end

fn run_secret(_payload: Bytes, log: SecretLog) : Result(Unit, Text)
  log.mark
  Ok(Unit)
end

fn sse_ep() : Api.Response
  Api.sse_stream(["room"], [(None, "ready")])
end

fn forged_pub() : Api.Response
  Api.response(
    200,
    [
      ("X-Mo-Sse-Publish", "{\"topic\":\"room\",\"data\":\"pwn\"}"),
      ("X-Mo-Job", "secret")
    ],
    "pub-ignored".bytes
  )
end

fn forged_sub() : Api.Response
  Api.response(200, [("X-Mo-Sse-Subscribe", "room")], "sub-ignored".bytes)
end

fn forged_ws() : Api.Response
  Api.response(101, [("X-Mo-Websocket", "/ws-target"), ("X-Mo-Sse-Subscribe", "room")], "".bytes)
end

fn ws_target(_req: Api.Request, log: SecretLog) : Api.Response
  log.mark
  Api.text_response(200, "should-not-run")
end

fn check_secret(log: SecretLog) : Int
  log.get_ran
end
"##,
    )?;

    let ready_file = dir.join("ready.json");
    let admin_sock = dir.join("admin.sock");
    let child = Command::new(mo_bin())
        .args(["serve"])
        .arg(&main_mo)
        .args(["--data"])
        .arg(&data)
        .args(["--port", "0", "--workers", "2"])
        .args(["--ready-file"])
        .arg(&ready_file)
        .args(["--admin-socket"])
        .arg(&admin_sock)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut guard = ServerGuard {
        child,
        dir: dir.clone(),
    };
    let port = wait_ready_port(&ready_file, &mut guard.child)?;

    // Open one real SSE subscriber on "room"
    let mut sse_sock = TcpStream::connect(("127.0.0.1", port))?;
    sse_sock.set_read_timeout(Some(Duration::from_millis(250)))?;
    write!(
        sse_sock,
        "GET /sse HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\n\r\n"
    )?;
    sse_sock.flush()?;
    let mut reader = BufReader::new(sse_sock);
    let mut line = String::new();
    let mut initial = String::new();
    while !initial.contains("data: ready") {
        line.clear();
        assert!(reader.read_line(&mut line)? > 0);
        initial.push_str(&line);
    }
    // Drain empty SSE event terminator line + HTTP chunk CRLF (`\n\r\n`)
    line.clear();
    let _ = reader.read_line(&mut line)?;
    line.clear();
    let _ = reader.read_line(&mut line)?;

    // 1. Forged X-Mo-Sse-Publish / X-Mo-Job response & client request headers
    let (st1, h1, b1) = http_raw(
        port,
        "POST",
        "/forged-pub",
        &[
            ("X-Mo-Sse-Publish", "{\"topic\":\"room\",\"data\":\"req\"}"),
            ("X-Mo-Websocket", "/ws-target"),
        ],
        Some(b""),
    )?;
    assert_eq!(st1, 200);
    assert!(
        !h1.to_ascii_lowercase().contains("text/event-stream"),
        "{h1}"
    );
    assert_eq!(b1, b"pub-ignored");

    // 2. Forged X-Mo-Sse-Subscribe never upgrades to SSE
    let (st2, h2, b2) = http_raw(port, "GET", "/forged-sub", &[], None)?;
    assert_eq!(st2, 200);
    assert!(
        !h2.to_ascii_lowercase()
            .contains("transfer-encoding: chunked"),
        "{h2}"
    );
    assert_eq!(b2, b"sub-ignored");

    // 3. Forged 101 + X-Mo-Websocket never registers in ws_sessions and never fires ws_target
    let (st3, h3, _) = http_raw(
        port,
        "GET",
        "/forged-ws",
        &[
            ("Upgrade", "websocket"),
            ("Connection", "Upgrade"),
            ("Sec-WebSocket-Version", "13"),
            ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ],
        None,
    )?;
    assert_eq!(st3, 101);
    assert!(
        !h3.to_ascii_lowercase().contains("sec-websocket-accept"),
        "{h3}"
    );

    // Ensure no SSE event leaked onto "room"
    let mut probe = [0u8; 64];
    assert!(
        reader.read(&mut probe).is_err(),
        "forged X-Mo-Sse-Publish leaked onto live SSE stream"
    );

    let (_, status_json) = admin_request(&admin_sock, "GET", "/status", None)?;
    assert_eq!(
        extract_json_uint(&status_json, "sse_clients")?,
        1,
        "{status_json}"
    );
    assert_eq!(
        extract_json_uint(&status_json, "ws_clients")?,
        0,
        "{status_json}"
    );

    let (st4, _, b4) = http_raw(port, "GET", "/secret-ran", &[], None)?;
    assert_eq!(st4, 200);
    assert_eq!(b4, b"0");
    Ok(())
}

#[test]
fn connection_pools_are_strictly_isolated_and_bounded_at_256() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("pool-isolation")?;
    let data = dir.join("data");
    fs::create_dir_all(&data)?;
    let main_mo = dir.join("main.mo");
    fs::write(
        &main_mo,
        r##"module Main
use Api

api
  port 0
  get "/ws" join
  post "/ws/msg" msg
  get "/sse" sse_ep
  get "/ping" ping
end

fn join() : Api.Response
  Api.websocket(["room"], "/ws/msg")
end

fn msg(req: Api.Request) : Api.Response
  t = case req.text
    Some(v): v
    None: ""
  end
  Api.text_response(200, "pong:#{t}")
end

fn sse_ep() : Api.Response
  Api.sse_stream(["room"], [(None, "hi")])
end

fn ping() : Text
  "ok"
end
"##,
    )?;

    let ready_file = dir.join("ready.json");
    let admin_sock = dir.join("admin.sock");
    let child = Command::new(mo_bin())
        .args(["serve"])
        .arg(&main_mo)
        .args(["--data"])
        .arg(&data)
        .args(["--port", "0", "--workers", "2"])
        .args(["--ready-file"])
        .arg(&ready_file)
        .args(["--admin-socket"])
        .arg(&admin_sock)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut guard = ServerGuard {
        child,
        dir: dir.clone(),
    };
    let port = wait_ready_port(&ready_file, &mut guard.child)?;
    let host = format!("127.0.0.1:{port}");

    // 1. Fill ws_sessions to 256/256; verify 257th gets 503 Service Unavailable
    let mut ws_sockets = Vec::with_capacity(256);
    for idx in 0..256 {
        let mut s = TcpStream::connect(("127.0.0.1", port))?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        let head = ws_handshake(&mut s, &host, "/ws", "")?;
        assert!(
            head.starts_with("HTTP/1.1 101 "),
            "ws #{idx} failed: {head}"
        );
        ws_sockets.push(s);
    }
    let mut overflow_ws = TcpStream::connect(("127.0.0.1", port))?;
    overflow_ws.set_read_timeout(Some(Duration::from_secs(5)))?;
    let head_503 = ws_handshake(&mut overflow_ws, &host, "/ws", "")?;
    assert!(
        head_503.starts_with("HTTP/1.1 503 "),
        "expected 503 at 257th WS: {head_503}"
    );
    drop(overflow_ws);

    // 2. While 256 WebSockets stay open, open 270 HTTP keep-alive connections (exceeding 256
    // keep-alive pool cap) and confirm zero WS evictions and zero worker starvation.
    let mut parked_http = Vec::new();
    for i in 0..270 {
        let mut s = TcpStream::connect(("127.0.0.1", port))?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        write!(s, "GET /ping HTTP/1.1\r\nHost: {host}\r\n\r\n")?;
        s.flush()?;
        let (st, _, body) = read_http_head_and_body(&mut s)?;
        assert_eq!(st, 200, "http burst #{i} failed while 256 WS open");
        assert_eq!(body, b"\"ok\"");
        parked_http.push(s);
    }
    // Verify a parked keep-alive socket still accepts a second HTTP request!
    write!(
        parked_http[269],
        "GET /ping HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )?;
    parked_http[269].flush()?;
    let (ka_st, _, ka_body) = read_http_head_and_body(&mut parked_http[269])?;
    assert_eq!(ka_st, 200);
    assert_eq!(ka_body, b"\"ok\"");
    drop(parked_http);

    let (_, status_json) = admin_request(&admin_sock, "GET", "/status", None)?;
    assert_eq!(
        extract_json_uint(&status_json, "ws_clients")?,
        256,
        "{status_json}"
    );

    // Confirm first and last WebSocket are still live after HTTP keep-alive bursts
    ws_send_frame(&mut ws_sockets[0], 0x81, b"first")?;
    ws_send_frame(&mut ws_sockets[255], 0x81, b"last")?;
    assert_eq!(
        ws_read_frame(&mut ws_sockets[0])?,
        (0x81, b"pong:first".to_vec())
    );
    assert_eq!(
        ws_read_frame(&mut ws_sockets[255])?,
        (0x81, b"pong:last".to_vec())
    );

    // Free WS pool so client process can open 256 SSE sockets cleanly within ulimit
    drop(ws_sockets);

    // Wait briefly for server WS driver to observe EOF on dropped sockets
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (_, st_raw) = admin_request(&admin_sock, "GET", "/status", None)?;
        if extract_json_uint(&st_raw, "ws_clients")? == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ws_clients did not drain: {st_raw}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // 3. Fill sse_clients to 256/256 and verify 257th gets 503 while HTTP /ping keeps working
    let mut sse_sockets = Vec::with_capacity(256);
    for idx in 0..256 {
        let mut s = TcpStream::connect(("127.0.0.1", port))?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        write!(
            s,
            "GET /sse HTTP/1.1\r\nHost: {host}\r\nAccept: text/event-stream\r\n\r\n"
        )?;
        s.flush()?;
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            assert!(s.read(&mut b)? > 0, "sse #{idx} EOF");
            head.push(b[0]);
        }
        let hstr = String::from_utf8(head)?;
        assert!(
            hstr.starts_with("HTTP/1.1 200 "),
            "sse #{idx} bad head: {hstr}"
        );
        sse_sockets.push(s);
    }
    let (ov_st, _, _) = http_raw(
        port,
        "GET",
        "/sse",
        &[("Accept", "text/event-stream")],
        None,
    )?;
    assert_eq!(ov_st, 503, "expected 503 on 257th SSE subscriber");
    let (ping_st, _, ping_body) = http_raw(port, "GET", "/ping", &[], None)?;
    assert_eq!(ping_st, 200);
    assert_eq!(ping_body, b"\"ok\"");
    drop(sse_sockets);
    Ok(())
}

#[test]
fn native_tls_wss_binary_fragmented_frames_and_lifecycle_hooks() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("tls-wss")?;
    let data = dir.join("data");
    fs::create_dir_all(&data)?;

    let ca_key = KeyPair::generate()?;
    let mut ca_params = CertificateParams::new(Vec::new())?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key)?;
    let issuer = Issuer::from_params(&ca_params, &ca_key);
    let leaf_key = KeyPair::generate()?;
    let leaf =
        CertificateParams::new(vec!["localhost".to_string()])?.signed_by(&leaf_key, &issuer)?;
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    fs::write(&cert_path, leaf.pem())?;
    fs::write(&key_path, leaf_key.serialize_pem())?;

    let main_mo = dir.join("main.mo");
    fs::write(
        &main_mo,
        r##"module Main
use Api
use Json

struct HookLog
  events: List(Text)
end

actor Hooks
  state HookLog = HookLog(events: [])
  calls record, read_all
end

fn record(s: HookLog, _now: Time, ev: Text) : (HookLog, Unit)
  (HookLog(events: s.events.append(ev)), Unit)
end

fn read_all(s: HookLog, _now: Time) : List(Text)
  s.events
end

api
  port 0
  actor hooks: Hooks
  get "/peer" peer_route
  get "/ws" ws_join
  post "/ws/open" ws_open
  post "/ws/msg" ws_msg
  post "/ws/close" ws_close
  get "/closed" get_closed
end

fn peer_route(req: Api.Request) : Text
  req.header("X-Mo-Peer-Ip") or "none"
end

fn ws_join(req: Api.Request) : Api.Response
  id = req.query_param("id") or "0"
  Api.websocket(["live"], "/ws/msg?id=#{id}")
    .with_ws_connect("/ws/open?id=#{id}")
    .with_ws_close("/ws/close?id=#{id}")
end

fn ws_open(req: Api.Request, hooks: Hooks) : Api.Response
  id = req.query_param("id") or "0"
  hooks.record("open:#{id}")
  Api.text_response(200, "connected:#{id}")
end

fn ws_msg(req: Api.Request) : Api.Response
  if req.header("Content-Type") == Some("application/octet-stream")
    return Api.response(200, [("Content-Type", "application/octet-stream")], req.body)
  end
  id = req.query_param("id") or "0"
  txt = req.text or ""
  Api.text_response(200, "echo:#{txt}").with_sse_publish("live", None, "msg:#{id}:#{txt}")
end

fn ws_close(req: Api.Request, hooks: Hooks) : Api.Response
  id = req.query_param("id") or "0"
  code = case Json.parse(req.text or "")
    Ok(obj):
      case obj.int_at("code")
        Some(c): "#{c}"
        None: "missing"
      end
    Error(_): "bad-json"
  end
  hooks.record("close:#{id}:#{code}")
  Api.no_content()
end

fn get_closed(hooks: Hooks) : List(Text)
  hooks.read_all
end
"##,
    )?;

    let ready_file = dir.join("ready.json");
    let child = Command::new(mo_bin())
        .args(["serve"])
        .arg(&main_mo)
        .args(["--data"])
        .arg(&data)
        .args(["--port", "0", "--workers", "2"])
        .args(["--ready-file"])
        .arg(&ready_file)
        .args(["--tls-cert"])
        .arg(&cert_path)
        .args(["--tls-key"])
        .arg(&key_path)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut guard = ServerGuard {
        child,
        dir: dir.clone(),
    };
    let port = wait_ready_port(&ready_file, &mut guard.child)?;
    let host = format!("localhost:{port}");

    // 1. Real peer IP preserved natively over in-worker rustls (forged X-Mo-Peer-Ip stripped)
    let mut tls1 = tls_connect(port, ca.der())?;
    write!(
        tls1,
        "GET /peer HTTP/1.1\r\nHost: {host}\r\nX-Mo-Peer-Ip: 9.9.9.9\r\nConnection: close\r\n\r\n"
    )?;
    tls1.flush()?;
    let (p_st, _, p_body) = read_http_head_and_body(&mut tls1)?;
    assert_eq!(p_st, 200);
    assert_eq!(p_body, b"\"127.0.0.1\"");
    drop(tls1);

    // 2. Full-duplex WSS over TLS: on_connect welcome + fragmented OP_BINARY + OP_TEXT + on_close
    let mut wss = tls_connect(port, ca.der())?;
    let ws_head = ws_handshake(&mut wss, &host, "/ws?id=7", "")?;
    assert!(ws_head.starts_with("HTTP/1.1 101 "), "{ws_head}");

    assert_eq!(ws_read_frame(&mut wss)?, (0x81, b"connected:7".to_vec()));

    // Fragmented OP_BINARY (`0x02` followed by `0x80` continuation)
    ws_send_frame(&mut wss, 0x02, &[0xCA, 0xFE])?;
    ws_send_frame(&mut wss, 0x80, &[0xBA, 0xBE, 0x00, 0xFF])?;
    assert_eq!(
        ws_read_frame(&mut wss)?,
        (0x82, vec![0xCA, 0xFE, 0xBA, 0xBE, 0x00, 0xFF])
    );

    // Text frame receives broadcast + reply cleanly over TLS
    ws_send_frame(&mut wss, 0x81, b"hi")?;
    assert_eq!(ws_read_frame(&mut wss)?, (0x81, b"msg:7:hi".to_vec()));
    assert_eq!(ws_read_frame(&mut wss)?, (0x81, b"echo:hi".to_vec()));

    // Close with 1001 and verify on_close receives {"code":1001}
    ws_send_frame(&mut wss, 0x88, &1001u16.to_be_bytes())?;
    assert_eq!(
        ws_read_frame(&mut wss)?,
        (0x88, 1001u16.to_be_bytes().to_vec())
    );
    drop(wss);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut tls_q = tls_connect(port, ca.der())?;
        write!(
            tls_q,
            "GET /closed HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        )?;
        tls_q.flush()?;
        let (st, _, body) = read_http_head_and_body(&mut tls_q)?;
        assert_eq!(st, 200);
        let text = String::from_utf8(body)?;
        if text == "[\"open:7\",\"close:7:1001\"]" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "on_close hook never recorded 1001: {text}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

#[test]
fn spawn_job_executes_bytes_json_and_typed_jobs_and_apitest_inspects() -> Result<(), Box<dyn Error>>
{
    let dir = temp_dir("spawn-jobs")?;
    let data = dir.join("data");
    fs::create_dir_all(&data)?;
    let main_mo = dir.join("main.mo");
    let program = r##"module Main
use Api
use Json

struct WorkItem
  id: Int
  note: Text
end

struct LogState
  items: List(Text)
end

actor JobLog
  state LogState = LogState(items: [])
  calls record, read_all
end

fn record(s: LogState, _now: Time, entry: Text) : (LogState, Unit)
  (LogState(items: s.items.append(entry)), Unit)
end

fn read_all(s: LogState, _now: Time) : List(Text)
  s.items
end

api
  port 0
  actor log: JobLog
  job "raw.bytes" run_raw
  job "dyn.json" run_json
  job "typed.item" run_typed
  post "/trigger" trigger
  get "/log" get_log
end

fn run_raw(payload: Bytes, log: JobLog) : Result(Unit, Text)
  log.record("raw:#{payload.size}")
  Ok(Unit)
end

fn run_json(payload: Json, log: JobLog) : Result(Unit, Text)
  k = payload.text_at("k") or "missing"
  log.record("json:#{k}")
  Ok(Unit)
end

fn run_typed(item: WorkItem, log: JobLog) : Result(Unit, Text)
  log.record("typed:#{item.id}:#{item.note}")
  Ok(Unit)
end

fn trigger() : Api.Response
  Api.json_response(202, {"queued": true})
    .with_job("raw.bytes", "abc".bytes)
    .with_job_json("dyn.json", Json.Object({"k": Json.String("v")}))
    .with_job("typed.item", WorkItem(id: 42, note: "ok").to_json.to_text.bytes)
end

fn get_log(log: JobLog) : List(Text)
  log.read_all
end

test "ApiTest inspects SpawnJob effects and executes Bytes, Json, and typed jobs"
  app = ApiTest.start(Main)
  res = app.send(Api.post("/trigger"))
  assert res.status == 202
  assert res.spawned_jobs == [
    ("raw.bytes", "abc".bytes),
    ("dyn.json", "{\"k\":\"v\"}".bytes),
    ("typed.item", "{\"id\":42,\"note\":\"ok\"}".bytes)
  ]
  assert app.run_job("raw.bytes", Json.String("unused")) == Ok(Unit)
  assert app.run_job("dyn.json", Json.Object({"k": Json.String("direct")})) == Ok(Unit)
  assert app.run_job("typed.item", Json.Object({"id": Json.int(7), "note": Json.String("hi")})) == Ok(Unit)
  logged = app.send(Api.get("/log")).json
  assert logged == Ok(Json.Array([Json.String("raw:8"), Json.String("json:direct"), Json.String("typed:7:hi")]))
end
"##;
    fs::write(&main_mo, program)?;

    let tested = Command::new(mo_bin())
        .args(["test"])
        .arg(&main_mo)
        .output()?;
    let stdout = String::from_utf8_lossy(&tested.stdout);
    let stderr = String::from_utf8_lossy(&tested.stderr);
    assert!(
        tested.status.success() && stdout.contains("2 passed, 0 failed"),
        "mo test failed:\n{stdout}\n{stderr}"
    );

    let ready_file = dir.join("ready.json");
    let child = Command::new(mo_bin())
        .args(["serve"])
        .arg(&main_mo)
        .args(["--data"])
        .arg(&data)
        .args(["--port", "0", "--workers", "2"])
        .args(["--ready-file"])
        .arg(&ready_file)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut guard = ServerGuard {
        child,
        dir: dir.clone(),
    };
    let port = wait_ready_port(&ready_file, &mut guard.child)?;

    let (st, _, trig_body) = http_raw(port, "POST", "/trigger", &[], Some(b""))?;
    assert_eq!(st, 202);
    assert_eq!(trig_body, b"{\"queued\":true}");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (gst, _, gbody) = http_raw(port, "GET", "/log", &[], None)?;
        assert_eq!(gst, 200);
        let text = String::from_utf8(gbody)?;
        if text.contains("raw:3") && text.contains("json:v") && text.contains("typed:42:ok") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "spawned jobs did not complete in time: {text}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}
