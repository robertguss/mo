#![forbid(unsafe_code)]

//! End-to-end integration tests for Slice 1.1:
//! - Unified `durable actor` persistence on `ServiceStore` + `ServiceLoop` (`<data>/service.sqlite`
//!   for 1 actor, `<data>/actors/<ActorName>.sqlite` mode 0700/0600 for >1 actors, read-only calls
//!   never writing WAL log rows, `entry_file = None` restart from `program.bundle`)
//! - Exit statuses `MO_EXIT_STORE_BUSY = 75` and `MO_EXIT_SERVICE_STOPPED = 69`
//! - `--actor NAME` across `history`, `fetch`, `query`, `replay`, `rehearse`, `push`, and unified
//!   `--admin-socket` `/mcp` dispatch
//! - `mcp "/path"` inside `api`/`scope` (`ActorType.call`, `readOnlyHint`, doc descriptions, DI,
//!   `wrap`, `auth`, `Mcp-Session-Id` lifecycle + `404` on closed session, `10 MiB` -> `413`,
//!   `ApiTest.mcp_call` / `app.mcp_call`)
//! - `Actor.state`, `E0098`, `E0099`, and `E1408`.

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mo-s1-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_ready_port(child: &mut Child, ready_file: &Path) -> Result<u16, Box<dyn Error>> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(ready_file)
            && let Some(pos) = text.find("\"port\":")
        {
            let rest = &text[pos + 7..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(port) = digits.parse::<u16>()
                && port > 0
            {
                return Ok(port);
            }
        }
        if let Some(status) = child.try_wait()? {
            let mut err = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                let _ = stderr.read_to_string(&mut err);
            }
            return Err(format!("mo serve exited early with {status}: {err}").into());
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
    body: &[u8],
) -> Result<(u16, String, Vec<u8>), Box<dyn Error>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json, text/event-stream\r\n"
    );
    if !body.is_empty() {
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()?;
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp)?;
    let sep = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("missing HTTP header separator")?;
    let resp_head = std::str::from_utf8(&resp[..sep])?.to_string();
    let status: u16 = resp_head
        .split_whitespace()
        .nth(1)
        .ok_or("missing status")?
        .parse()?;
    Ok((status, resp_head, resp[sep + 4..].to_vec()))
}

fn extract_header(head: &str, name: &str) -> Option<String> {
    let low = name.to_ascii_lowercase();
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().to_ascii_lowercase() == low
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

#[cfg(unix)]
fn unix_post_mcp(
    socket: &Path,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Result<(u16, Vec<u8>), Box<dyn Error>> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2025-11-25\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("Connection: close\r\n\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes())?;
    stream.flush()?;
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp)?;
    let sep = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("missing HTTP header separator on unix admin socket")?;
    let head = std::str::from_utf8(&resp[..sep])?;
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .ok_or("missing status")?
        .parse()?;
    Ok((status, resp[sep + 4..].to_vec()))
}

#[cfg(unix)]
#[test]
fn multi_durable_actor_store_layout_permissions_read_only_no_log_and_offline_actor_cli()
-> Result<(), Box<dyn Error>> {
    let dir = temp_dir("multi-actor")?;
    let data = dir.join("data");
    let v1_dir = dir.join("v1");
    let v2_dir = dir.join("v2");
    fs::create_dir_all(&data)?;
    fs::create_dir_all(&v1_dir)?;
    fs::create_dir_all(&v2_dir)?;

    let alpha_mo = r#"module AlphaMod
expose Alpha, CounterState(..), inc, peek

struct CounterState
  total: Int
end

durable actor Alpha
  state CounterState = CounterState(total: 10)
  calls inc, peek
end

## Add delta to counter.
fn inc(s: CounterState, _now: Time, d: Int) : (CounterState, Int)
  n = s.total + d
  (CounterState(total: n), n)
end

## Read counter without writing WAL log rows.
fn peek(s: CounterState, _now: Time) : Int
  s.total
end
"#;

    let beta_mo = r##"module BetaMod
expose Beta, BetaState(..), set_note, boom, query_beta

struct BetaState
  note: Text
end

durable actor Beta
  state BetaState = BetaState(note: "init")
  calls set_note, boom
end

fn set_note(_s: BetaState, _now: Time, msg: Text) : (BetaState, Text)
  (BetaState(note: msg), msg)
end

fn boom(_s: BetaState, _now: Time, _tag: Text) : Text
  stop "beta boom"
end

fn query_beta(s: BetaState, _at: Time, tag: Text) : Text
  "#{s.note}:#{tag}"
end
"##;

    let main_v1 = r#"module Main
use AlphaMod{Alpha}
use BetaMod{Beta}

api
  port 8080
  actor a: Alpha
  actor b: Beta
  get "/health" health
  mcp "/mcp"
    Alpha.inc
    Alpha.peek
    Beta.set_note
    Beta.boom
  end
end

fn health() : Text
  "ok"
end
"#;

    fs::write(v1_dir.join("alpha-mod.mo"), alpha_mo)?;
    fs::write(v1_dir.join("beta-mod.mo"), beta_mo)?;
    fs::write(v1_dir.join("main.mo"), main_v1)?;

    let alpha_mo_v2 = r#"module AlphaMod
expose Alpha, CounterState(..), inc, peek, migrate_alpha
use UpgradeOld

struct CounterState
  total: Int
  label: Text
end

durable actor Alpha
  state CounterState = CounterState(total: 0, label: "fresh")
  calls inc, peek
end

fn inc(s: CounterState, _now: Time, d: Int) : (CounterState, Int)
  n = s.total + d
  (CounterState(total: n, label: s.label), n)
end

fn peek(s: CounterState, _now: Time) : Int
  s.total
end

fn migrate_alpha(old: UpgradeOld.CounterState) : CounterState
  CounterState(total: old.total + 100, label: "migrated")
end
"#;

    let main_v2 = r#"module Main
use AlphaMod{Alpha}
use BetaMod{Beta}

api
  port 8080
  actor a: Alpha
  actor b: Beta
  get "/health" health
  mcp "/mcp"
    Alpha.inc
    Alpha.peek
    Beta.set_note
    Beta.boom
  end
end

fn health() : Text
  "ok-v2"
end
"#;

    fs::write(v2_dir.join("alpha-mod.mo"), alpha_mo_v2)?;
    fs::write(v2_dir.join("beta-mod.mo"), beta_mo)?;
    fs::write(v2_dir.join("main.mo"), main_v2)?;

    let ready1 = dir.join("ready1.json");
    let sock1 = dir.join("admin1.sock");
    let alpha_export = dir.join("alpha.moex");
    let beta_fail_export = dir.join("beta-fail.moex");

    {
        let child = Command::new(mo_bin())
            .args([
                "serve",
                "--unconfined",
                "--data",
                data.to_str().ok_or("utf8")?,
                "--port",
                "0",
                "--ready-file",
                ready1.to_str().ok_or("utf8")?,
                "--admin-socket",
                sock1.to_str().ok_or("utf8")?,
            ])
            .arg(v1_dir.join("main.mo"))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut guard = ChildGuard(child);
        let port = wait_ready_port(&mut guard.0, &ready1)?;

        let actors_dir = data.join("actors");
        let alpha_db = actors_dir.join("Alpha.sqlite");
        let beta_db = actors_dir.join("Beta.sqlite");
        assert!(!data.join("service.sqlite").exists());
        assert_eq!(
            fs::metadata(&actors_dir)?.permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(fs::metadata(&alpha_db)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&beta_db)?.permissions().mode() & 0o777, 0o600);

        let (st, _, peek_body) = http_raw(
            port,
            "POST",
            "/mcp",
            &[],
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"peek","arguments":{}}}"#,
        )?;
        let peek_str = String::from_utf8(peek_body)?;
        if st != 200 {
            let _ = guard.0.kill();
            let _ = guard.0.wait();
            let mut err = String::new();
            if let Some(mut se) = guard.0.stderr.take() {
                let _ = se.read_to_string(&mut err);
            }
            return Err(format!("peek status={st} body={peek_str} stderr={err}").into());
        }
        assert!(
            peek_str.contains("\"structuredContent\":{\"value\":10}"),
            "{peek_str}"
        );
        // Read-only actor call must not advance head_sequence or append call_log rows.
        let (ov_st, ov_before) = unix_post_mcp(
            &sock1,
            "/mcp?actor=Alpha",
            &[],
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"mo-overview","arguments":{}}}"#,
        )?;
        assert_eq!(ov_st, 200);
        let ov_before_str = String::from_utf8(ov_before)?;
        assert!(
            ov_before_str.contains("\"encoded_sequence\":\"0\""),
            "read-only actor call must not append call_log rows: {ov_before_str}"
        );

        let (st, _, inc_body) = http_raw(
            port,
            "POST",
            "/mcp",
            &[],
            br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"inc","arguments":{"d":5}}}"#,
        )?;
        assert_eq!(st, 200);
        let inc_str = String::from_utf8(inc_body)?;
        assert!(
            inc_str.contains("\"structuredContent\":{\"value\":15}"),
            "{inc_str}"
        );

        let _ = http_raw(
            port,
            "POST",
            "/mcp",
            &[],
            br#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"set_note","arguments":{"msg":"hello"}}}"#,
        )?;
        let (st, _, boom_body) = http_raw(
            port,
            "POST",
            "/mcp",
            &[],
            br#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"boom","arguments":{"_tag":"c1"}}}"#,
        )?;
        assert_eq!(st, 200);
        assert!(
            String::from_utf8_lossy(&boom_body).contains("\"isError\":true"),
            "{}",
            String::from_utf8_lossy(&boom_body)
        );

        // Unified --admin-socket `/mcp` routes to selected durable actor via `?actor=` or `X-Mo-Actor`.
        let (adm_st, adm_alpha) = unix_post_mcp(
            &sock1,
            "/mcp?actor=Alpha",
            &[],
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"mo-overview","arguments":{}}}"#,
        )?;
        assert_eq!(adm_st, 200);
        assert!(
            String::from_utf8_lossy(&adm_alpha).contains("\"encoded_sequence\":\"1\""),
            "{}",
            String::from_utf8_lossy(&adm_alpha)
        );
        let (adm_st, adm_beta) = unix_post_mcp(
            &sock1,
            "/mcp",
            &[("X-Mo-Actor", "Beta")],
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"mo-failures","arguments":{}}}"#,
        )?;
        assert_eq!(adm_st, 200);
        let adm_beta_str = String::from_utf8_lossy(&adm_beta);
        assert!(
            adm_beta_str.contains("\"handler\":\"boom\"")
                && adm_beta_str.contains("\"reason\":\"stop\""),
            "{adm_beta_str}"
        );

        // `mo fetch` requires `--actor` when >1 durable actors exist, and exports both state & failure.
        let fetch_ambig = Command::new(mo_bin())
            .args([
                "fetch",
                "--admin-socket",
                sock1.to_str().ok_or("utf8")?,
                "--export",
                "state",
                "--out",
                dir.join("unused.moex").to_str().ok_or("utf8")?,
            ])
            .output()?;
        assert!(!fetch_ambig.status.success());

        let fetch_alpha = Command::new(mo_bin())
            .args([
                "fetch",
                "--admin-socket",
                sock1.to_str().ok_or("utf8")?,
                "--actor",
                "Alpha",
                "--export",
                "state",
                "--out",
                alpha_export.to_str().ok_or("utf8")?,
            ])
            .output()?;
        assert!(
            fetch_alpha.status.success(),
            "fetch Alpha failed: {}",
            String::from_utf8_lossy(&fetch_alpha.stderr)
        );

        let fetch_beta = Command::new(mo_bin())
            .args([
                "fetch",
                "--admin-socket",
                sock1.to_str().ok_or("utf8")?,
                "--actor",
                "Beta",
                "--export",
                "failure",
                "1",
                "--out",
                beta_fail_export.to_str().ok_or("utf8")?,
            ])
            .output()?;
        assert!(
            fetch_beta.status.success(),
            "fetch Beta failure failed: {}",
            String::from_utf8_lossy(&fetch_beta.stderr)
        );

        let push_alpha = || {
            Command::new(mo_bin())
                .arg("push")
                .arg(v2_dir.join("main.mo"))
                .arg("--admin-socket")
                .arg(&sock1)
                .args([
                    "--actor",
                    "Alpha",
                    "--migrate",
                    "AlphaMod.migrate_alpha",
                    "--json",
                ])
                .output()
        };

        // A failing candidate start job must not publish the new API or migrate Alpha.
        fs::write(
            v2_dir.join("main.mo"),
            format!(
                "{}\nfn refuse_start(_payload: Json) : Result(Unit, Text)\n  Error(\"not ready\")\nend\n",
                main_v2
                    .replace("module Main", "module Main\nuse Json")
                    .replace(
                        "  port 8080",
                        "  port 8080\n  job \"startup\" refuse_start every start"
                    )
            ),
        )?;
        let refused = push_alpha()?;
        assert!(!refused.status.success());
        let report = String::from_utf8(refused.stdout)?;
        assert!(report.contains("job startup failed at start"), "{report}");
        let (st, _, health) = http_raw(port, "GET", "/health", &[], &[])?;
        assert_eq!(st, 200);
        assert_eq!(health, br#""ok""#);

        fs::write(v2_dir.join("main.mo"), main_v2)?;
        // Reordering Beta's calls cannot be published by an upgrade targeting Alpha.
        fs::write(
            v2_dir.join("beta-mod.mo"),
            beta_mo.replace("calls set_note, boom", "calls boom, set_note"),
        )?;
        let refused = push_alpha()?;
        assert!(!refused.status.success());
        let report = String::from_utf8(refused.stdout)?;
        assert!(
            report.contains("the call interface of durable actor `BetaMod.Beta` changed"),
            "{report}"
        );

        // Live `mo push` targeting `--actor Alpha` with `--migrate`.
        fs::write(v2_dir.join("beta-mod.mo"), beta_mo)?;
        let push = push_alpha()?;
        let push_out = String::from_utf8(push.stdout)?;
        assert!(
            push.status.success(),
            "push failed: {push_out} {}",
            String::from_utf8_lossy(&push.stderr)
        );
        assert!(push_out.contains("\"status\":\"accepted\""), "{push_out}");
        assert!(push_out.contains("\"ordinal\":\"1\""), "{push_out}");

        let (st, _, peek_after_push) = http_raw(
            port,
            "POST",
            "/mcp",
            &[],
            br#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"peek","arguments":{}}}"#,
        )?;
        assert_eq!(st, 200);
        let peek2 = String::from_utf8(peek_after_push)?;
        assert!(
            peek2.contains("\"structuredContent\":{\"value\":115}"),
            "{peek2}"
        );
    }

    // Stopped offline tools: `mo history`, `mo query`, `mo replay`, `mo rehearse` with `--actor`.
    let hist_ambig = Command::new(mo_bin())
        .args(["history"])
        .arg(&data)
        .output()?;
    assert!(!hist_ambig.status.success());

    let hist_alpha = Command::new(mo_bin())
        .args(["history", "--actor", "Alpha", "--json"])
        .arg(&data)
        .output()?;
    assert!(hist_alpha.status.success());
    let hist_alpha_out = String::from_utf8(hist_alpha.stdout)?;
    assert!(
        hist_alpha_out.contains("\"ordinal\":\"1\""),
        "{hist_alpha_out}"
    );
    assert!(
        hist_alpha_out.contains("\"head\":\"1\""),
        "{hist_alpha_out}"
    );

    let hist_beta = Command::new(mo_bin())
        .args(["history", "--actor", "Beta", "--json"])
        .arg(&data)
        .output()?;
    assert!(hist_beta.status.success());
    let hist_beta_out = String::from_utf8(hist_beta.stdout)?;
    assert!(
        hist_beta_out.contains("\"handler\":\"boom\"")
            && hist_beta_out.contains("\"reason\":\"stop\""),
        "{hist_beta_out}"
    );

    let query_beta = Command::new(mo_bin())
        .args([
            "query",
            v1_dir.join("main.mo").to_str().ok_or("utf8")?,
            "BetaMod.query_beta",
            "--data",
            data.to_str().ok_or("utf8")?,
            "--actor",
            "Beta",
            "--failure",
            "1",
            "--json",
        ])
        .output()?;
    assert!(
        query_beta.status.success(),
        "query Beta failed: {}",
        String::from_utf8_lossy(&query_beta.stderr)
    );
    assert!(String::from_utf8(query_beta.stdout)?.contains("hello:c1"));

    let replay_beta = Command::new(mo_bin())
        .args([
            "replay",
            v1_dir.join("main.mo").to_str().ok_or("utf8")?,
            "--data",
            data.to_str().ok_or("utf8")?,
            "--actor",
            "Beta",
            "--failure",
            "1",
            "--json",
        ])
        .output()?;
    assert!(
        replay_beta.status.success(),
        "replay Beta failed: {}",
        String::from_utf8_lossy(&replay_beta.stderr)
    );
    let replay_out = String::from_utf8(replay_beta.stdout)?;
    assert!(
        replay_out.contains("\"outcome\":\"reproduced\""),
        "{replay_out}"
    );

    let old_bundle = dir.join("old.mosb");
    let cand_bundle = dir.join("cand.mosb");
    let write_bundle = |src_dir: &Path, out: &Path| -> Result<(), Box<dyn Error>> {
        let f0 = mo_service::binary::bundle::BundleFile {
            path: "main.mo".to_string(),
            content: fs::read(src_dir.join("main.mo"))?,
        };
        let f1 = mo_service::binary::bundle::BundleFile {
            path: "alpha-mod.mo".to_string(),
            content: fs::read(src_dir.join("alpha-mod.mo"))?,
        };
        let f2 = mo_service::binary::bundle::BundleFile {
            path: "beta-mod.mo".to_string(),
            content: fs::read(src_dir.join("beta-mod.mo"))?,
        };
        let (bytes, _) =
            mo_service::binary::bundle::write_bundle("main.mo", &[f0, f1, f2]).ok_or("bundle")?;
        fs::write(out, bytes)?;
        Ok(())
    };
    write_bundle(&v1_dir, &old_bundle)?;
    write_bundle(&v2_dir, &cand_bundle)?;

    let rehearse = Command::new(mo_bin())
        .args([
            "rehearse",
            "--artifact",
            alpha_export.to_str().ok_or("utf8")?,
            "--old-bundle",
            old_bundle.to_str().ok_or("utf8")?,
            "--candidate",
            cand_bundle.to_str().ok_or("utf8")?,
            "--actor",
            "Alpha",
            "--migrate",
            "AlphaMod.migrate_alpha",
            "--json",
        ])
        .output()?;
    assert!(
        rehearse.status.success(),
        "rehearse Alpha failed: {} {}",
        String::from_utf8_lossy(&rehearse.stdout),
        String::from_utf8_lossy(&rehearse.stderr)
    );
    let rehearse_out = String::from_utf8(rehearse.stdout)?;
    assert!(
        rehearse_out.contains("\"status\":\"accepted\"")
            && rehearse_out.contains("\"state_valid\":true"),
        "{rehearse_out}"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[cfg(unix)]
#[test]
fn api_startup_migration_preserves_the_store_on_listener_failure() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("checked-restart")?;
    let data = dir.join("data");
    let old = dir.join("old");
    let new = dir.join("new");
    for folder in [&data, &old, &new] {
        fs::create_dir(folder)?;
    }

    let api = r#"
api
  actor counter: Counter
  mcp "/mcp"
    Counter.read_value
  end
end
"#;
    let old_program = r#"module Main
struct State
  count: Int
end

durable actor Counter
  state State = State(count: 7)
  calls read_value
end

fn read_value(s: State, _at: Time) : Int
  s.count
end
"#;
    let new_program = r#"module Main
use UpgradeOld

struct State
  value: Int
end

durable actor Counter
  state State = State(value: 0)
  calls read_value
end

fn read_value(s: State, _at: Time) : Int
  s.value
end

fn migrate(old: UpgradeOld.State) : State
  State(value: old.count + 10)
end
"#;
    let old_source = old.join("main.mo");
    let new_source = new.join("main.mo");
    fs::write(&old_source, format!("{old_program}{api}"))?;
    fs::write(&new_source, format!("{new_program}{api}"))?;

    let make_server = || {
        let mut cmd = Command::new(mo_bin());
        cmd.args(["serve", "--port", "0", "--data"])
            .arg(&data)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        cmd
    };
    let read = |port| -> Result<Vec<u8>, Box<dyn Error>> {
        let (status, _, body) = http_raw(port, "POST", "/mcp", &[],
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_value","arguments":{}}}"#)?;
        assert_eq!(status, 200);
        Ok(body)
    };

    let legacy = data.join("actors.sqlite");
    fs::write(&legacy, b"legacy snapshot")?;
    let refusal = make_server().arg(&old_source).output()?;
    assert!(!refusal.status.success());
    assert!(String::from_utf8_lossy(&refusal.stderr).contains("legacy durable actor snapshots"));
    assert_eq!(fs::read(&legacy)?, b"legacy snapshot");
    assert!(!data.join("service.sqlite").exists());
    fs::remove_file(legacy)?;

    {
        let ready = dir.join("ready-old.json");
        let mut server = ChildGuard(
            make_server()
                .arg("--ready-file")
                .arg(&ready)
                .arg(&old_source)
                .spawn()?,
        );
        let port = wait_ready_port(&mut server.0, &ready)?;
        assert!(String::from_utf8_lossy(&read(port)?).contains("\"value\":7"));
    }

    let db = data.join("service.sqlite");
    let get_active = || -> Result<mo_service::store::programs::StoredProgram, Box<dyn Error>> {
        mo_service::store::history::read_program_from_file(&db)
            .map_err(|err| format!("expected a readable store: {err:?}"))?
            .ok_or_else(|| "expected a recorded program".into())
    };
    let before = get_active()?;
    let wrong_owner = new.join("other.mo");
    fs::write(
        &wrong_owner,
        format!(
            "{}{api}",
            old_program.replacen("module Main", "module Other", 1)
        ),
    )?;
    let refusal = make_server().arg(&wrong_owner).output()?;
    assert!(!refusal.status.success());
    assert!(String::from_utf8_lossy(&refusal.stderr).contains("E1430: source differs"));
    let refusal = make_server()
        .args(["--upgrade", "--unconfined"])
        .arg(&wrong_owner)
        .output()?;
    assert!(!refusal.status.success());
    assert!(
        String::from_utf8_lossy(&refusal.stderr)
            .contains("saved state belongs to actor `Main.Counter`")
    );
    assert_eq!(get_active()?, before);

    let blocked = dir.join("admin.sock");
    fs::write(&blocked, b"not a socket")?;
    let upgrade = || {
        let mut cmd = make_server();
        cmd.args([
            "--unconfined",
            "--upgrade",
            "--actor",
            "Counter",
            "--migrate",
            "migrate",
        ])
        .arg(&new_source);
        cmd
    };
    let refusal = upgrade().arg("--admin-socket").arg(&blocked).output()?;
    assert!(!refusal.status.success());
    assert!(String::from_utf8_lossy(&refusal.stderr).contains("could not bind --admin-socket"));
    assert_eq!(get_active()?, before);
    assert_eq!(fs::read(&blocked)?, b"not a socket");

    {
        let ready = dir.join("ready-new.json");
        let mut server = ChildGuard(upgrade().arg("--ready-file").arg(&ready).spawn()?);
        let port = wait_ready_port(&mut server.0, &ready)?;
        assert!(String::from_utf8_lossy(&read(port)?).contains("\"value\":17"));
    }
    assert_eq!(get_active()?.ordinal, 1);
    {
        let ready = dir.join("ready-restart.json");
        let mut server = ChildGuard(make_server().arg("--ready-file").arg(&ready).spawn()?);
        let port = wait_ready_port(&mut server.0, &ready)?;
        assert!(String::from_utf8_lossy(&read(port)?).contains("\"value\":17"));
    }
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn single_durable_actor_service_sqlite_restart_busy_75_and_stopped_69() -> Result<(), Box<dyn Error>>
{
    let dir = temp_dir("single-actor")?;
    let data = dir.join("data");
    fs::create_dir_all(&data)?;
    let main_mo = dir.join("main.mo");
    fs::write(
        &main_mo,
        r##"module Main

durable actor Solo
  state Int = 0
  calls inc, read, crash_now
end

fn inc(s: Int, _now: Time, d: Int) : (Int, Int)
  n = s + d
  (n, n)
end

fn read(s: Int, _now: Time) : Text
  "#{s}"
end

fn crash_now(_s: Int, _now: Time) : Text
  stop "boom"
end

api
  port 8080
  actor solo: Solo
  get "/read" http_read
  mcp "/mcp"
    Solo.inc
    Solo.read
    Solo.crash_now
  end
end

fn http_read(solo: Solo) : Text
  solo.read
end
"##,
    )?;

    let ready1 = dir.join("ready1.json");
    {
        let child = Command::new(mo_bin())
            .args([
                "serve",
                "--data",
                data.to_str().ok_or("utf8")?,
                "--port",
                "0",
                "--ready-file",
                ready1.to_str().ok_or("utf8")?,
            ])
            .arg(&main_mo)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut guard = ChildGuard(child);
        let port = wait_ready_port(&mut guard.0, &ready1)?;

        assert!(data.join("service.sqlite").exists());
        assert!(!data.join("actors").exists());

        let (st, _, inc_body) = http_raw(
            port,
            "POST",
            "/mcp",
            &[],
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"inc","arguments":{"d":42}}}"#,
        )?;
        assert_eq!(st, 200);
        let inc_str = String::from_utf8_lossy(&inc_body);
        assert!(inc_str.contains("42"), "{inc_str}");

        // Second `mo serve` against the same `--data` while locked exits with 75 (MO_EXIT_STORE_BUSY).
        let busy = Command::new(mo_bin())
            .args([
                "serve",
                "--data",
                data.to_str().ok_or("utf8")?,
                "--port",
                "0",
            ])
            .arg(&main_mo)
            .output()?;
        assert_eq!(
            busy.status.code(),
            Some(75),
            "expected exit 75 store busy, stderr={}",
            String::from_utf8_lossy(&busy.stderr)
        );
    }

    // Restart with `entry_file = None` using recorded `program.bundle` in `<data>/service.sqlite`.
    let ready2 = dir.join("ready2.json");
    let mut server2 = Command::new(mo_bin())
        .args([
            "serve",
            "--data",
            data.to_str().ok_or("utf8")?,
            "--port",
            "0",
            "--ready-file",
            ready2.to_str().ok_or("utf8")?,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let port2 = wait_ready_port(&mut server2, &ready2)?;
    let (st, _, read_body) = http_raw(
        port2,
        "POST",
        "/mcp",
        &[],
        br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read","arguments":{}}}"#,
    )?;
    assert_eq!(st, 200);
    assert!(
        String::from_utf8_lossy(&read_body).contains("\"structuredContent\":{\"value\":\"42\"}"),
        "{}",
        String::from_utf8_lossy(&read_body)
    );

    // Exhaust the 3x5 supervisor restart window (15 defects) -> `mo serve` exits 69 (MO_EXIT_SERVICE_STOPPED).
    for i in 1..=15 {
        let _ = http_raw(
            port2,
            "POST",
            "/mcp",
            &[],
            format!(
                r#"{{"jsonrpc":"2.0","id":{i},"method":"tools/call","params":{{"name":"crash_now","arguments":{{}}}}}}"#
            )
            .as_bytes(),
        );
        if let Some(status) = server2.try_wait()? {
            assert_eq!(status.code(), Some(69), "expected exit 69 after stop");
            let _ = fs::remove_dir_all(&dir);
            return Ok(());
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(s) = server2.try_wait()? {
            break s;
        }
        assert!(Instant::now() < deadline, "server did not exit with 69");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(69));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn public_mcp_schemas_di_wrap_auth_session_lifecycle_body_cap_and_apitest()
-> Result<(), Box<dyn Error>> {
    let dir = temp_dir("mcp-features")?;
    let main_mo = dir.join("main.mo");
    fs::write(
        &main_mo,
        r##"module Main
use Api
use Json

struct Principal
  user: Text
end

enum ApiErr
  Denied
end

struct CounterState
  total: Int
end

durable actor Counter
  state CounterState = CounterState(total: 0)
  calls bump, current
end

## Increment counter.
fn bump(s: CounterState, _now: Time, amount: Int) : (CounterState, Int)
  n = s.total + amount
  (CounterState(total: n), n)
end

## Read current value.
fn current(s: CounterState, _now: Time) : Int
  s.total
end

fn auth_fn(req: Api.Request) : Result(Principal, ApiErr)
  return Ok(Principal(user: "ada")) if req.bearer_token == Some("secret-tok")
  Error(Denied)
end

fn wrap_root(req: Api.Request, next: fn(Api.Request) : Api.Response) : Api.Response
  next(req).with_header("X-Root-Wrap", "1")
end

fn wrap_scope(req: Api.Request, next: fn(Api.Request) : Api.Response) : Api.Response
  next(req).with_header("X-Scope-Wrap", "1")
end

## Add via DI handler.
fn fn_add(ctr: Counter, env: Env, x: Int) : Int
  bonus = case env.get("BONUS")
    Some(t): t.to_int or 0
    None: 0
  end
  ctr.bump(x + bonus)
end

## Auth-protected tool.
fn whoami(user: Principal, ctr: Counter) : Text
  "#{user.user}:#{ctr.current}"
end

api
  port 8080
  auth Principal via auth_fn
  status Denied = 401
  actor ctr: Counter
  wrap wrap_root
  get "/ping" ping_ok
  scope "/scoped"
    wrap wrap_scope
    mcp "/tools"
      Counter.current
      "custom_add" fn_add
      tool "whoami" whoami
    end
  end
end

fn ping_ok() : Text
  "pong"
end

test "ApiTest.mcp_call and app.mcp_call cover actor calls, DI, wrap and auth"
  c = Actor.start(Counter)
  env = Env.of({"BONUS": "3"})
  app = ApiTest.start(Main, c, env)
  r1 = ApiTest.mcp_call(app, "/scoped/tools", "custom_add", Json.Object({"x": Json.int(4)}))
  assert r1.status == 200
  assert r1.header("X-Root-Wrap") == Some("1")
  assert r1.header("X-Scope-Wrap") == Some("1")
  assert r1.text.contains?(":7")

  r2 = app.mcp_call("/scoped/tools", "current", Json.Object({}))
  assert r2.status == 401

  unauth = ApiTest.mcp_call(app, "/scoped/tools", "whoami", Json.Object({}))
  assert unauth.status == 401
end
"##,
    )?;

    let tested = Command::new(mo_bin()).arg("test").arg(&main_mo).output()?;
    assert!(
        tested.status.success(),
        "mo test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&tested.stdout),
        String::from_utf8_lossy(&tested.stderr)
    );

    #[cfg(unix)]
    {
        let data = dir.join("data");
        fs::create_dir_all(&data)?;
        let ready = dir.join("ready.json");
        let child = Command::new(mo_bin())
            .env("BONUS", "5")
            .args([
                "serve",
                "--data",
                data.to_str().ok_or("utf8")?,
                "--port",
                "0",
                "--ready-file",
                ready.to_str().ok_or("utf8")?,
            ])
            .arg(&main_mo)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut guard = ChildGuard(child);
        let port = wait_ready_port(&mut guard.0, &ready)?;

        let (st, head, _) = http_raw(
            port,
            "POST",
            "/scoped/tools",
            &[("MCP-Protocol-Version", "2025-06-18")],
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
        )?;
        assert_eq!(st, 200);
        let sid = extract_header(&head, "Mcp-Session-Id").ok_or("missing Mcp-Session-Id")?;

        let (st, _, list_body) = http_raw(
            port,
            "POST",
            "/scoped/tools",
            &[
                ("Mcp-Session-Id", &sid),
                ("MCP-Protocol-Version", "2025-06-18"),
            ],
            br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        )?;
        assert_eq!(st, 200);
        let list_str = String::from_utf8(list_body)?;
        assert!(list_str.contains("\"readOnlyHint\":true"), "{list_str}");
        assert!(list_str.contains("Read current value."), "{list_str}");

        let (st, call_head, call_body) = http_raw(
            port,
            "POST",
            "/scoped/tools",
            &[
                ("Mcp-Session-Id", &sid),
                ("Authorization", "Bearer secret-tok"),
                ("MCP-Protocol-Version", "2025-06-18"),
            ],
            br#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"custom_add","arguments":{"x":2}}}"#,
        )?;
        assert_eq!(st, 200);
        assert_eq!(
            extract_header(&call_head, "X-Root-Wrap").as_deref(),
            Some("1")
        );
        assert_eq!(
            extract_header(&call_head, "X-Scope-Wrap").as_deref(),
            Some("1")
        );
        assert!(
            String::from_utf8_lossy(&call_body).contains("\"structuredContent\":{\"value\":7}")
        );

        let (st, _, who_body) = http_raw(
            port,
            "POST",
            "/scoped/tools",
            &[
                ("Mcp-Session-Id", &sid),
                ("Authorization", "Bearer secret-tok"),
                ("MCP-Protocol-Version", "2025-06-18"),
            ],
            br#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"whoami","arguments":{}}}"#,
        )?;
        assert_eq!(st, 200);
        assert!(String::from_utf8_lossy(&who_body).contains("ada:7"));

        let (st, _, current_body) = http_raw(
            port,
            "POST",
            "/scoped/tools",
            &[("Authorization", "Bearer secret-tok")],
            br#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"current","arguments":{}}}"#,
        )?;
        assert_eq!(st, 200);
        assert!(
            String::from_utf8_lossy(&current_body).contains("\"structuredContent\":{\"value\":7}")
        );

        let (st, head, _) = http_raw(port, "GET", "/scoped/tools", &[], &[])?;
        assert_eq!(st, 405);
        assert_eq!(
            extract_header(&head, "Allow").as_deref(),
            Some("POST, DELETE")
        );

        let (st, _, _) = http_raw(
            port,
            "DELETE",
            "/scoped/tools",
            &[("Mcp-Session-Id", &sid)],
            &[],
        )?;
        assert_eq!(st, 200);

        let (st, _, _) = http_raw(
            port,
            "POST",
            "/scoped/tools",
            &[
                ("Mcp-Session-Id", &sid),
                ("MCP-Protocol-Version", "2025-06-18"),
            ],
            br#"{"jsonrpc":"2.0","id":5,"method":"tools/list","params":{}}"#,
        )?;
        assert_eq!(st, 404, "closed Mcp-Session-Id must return 404");

        // > 10 MiB payload must return 413 cleanly.
        let mut oversized_stream = TcpStream::connect(("127.0.0.1", port))?;
        oversized_stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let big_len = 10 * 1024 * 1024 + 64;
        let hdr = format!(
            "POST /scoped/tools HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {big_len}\r\nConnection: close\r\n\r\n"
        );
        oversized_stream.write_all(hdr.as_bytes())?;
        let _ = oversized_stream.flush();
        let mut resp = Vec::new();
        let _ = oversized_stream.read_to_end(&mut resp);
        let resp_head = String::from_utf8_lossy(&resp);
        assert!(
            resp_head.starts_with("HTTP/1.1 413"),
            "expected 413 for >10 MiB MCP body, got: {resp_head}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn actor_state_e0098_e0099_and_e1408_enforced() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("diags")?;

    let write_case = |tag: &str, src: &str| -> Result<PathBuf, Box<dyn Error>> {
        let sub = dir.join(tag);
        fs::create_dir_all(&sub)?;
        let p = sub.join("main.mo");
        fs::write(&p, src)?;
        Ok(p)
    };

    // 1. Actor.state works in test and returns ServiceDown after crash.
    let state_ok = write_case(
        "state_ok",
        r#"module Main
actor Box
  state Int = 7
  calls bump
end
fn bump(s: Int, _t: Time) : (Int, Int)
  (s + 1, s + 1)
end
test "Actor.state reads live and crashed states"
  b = Actor.start(Box)
  assert Actor.state(b) == Ok(7)
  assert b.bump == 8
  assert Actor.state(b) == Ok(8)
  Actor.crash(b)
  assert Actor.state(b) == Error(ServiceDown)
end
"#,
    )?;
    let out = Command::new(mo_bin()).arg("test").arg(&state_ok).output()?;
    assert!(
        out.status.success(),
        "Actor.state test failed: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. Actor.state rejected outside test/promise with E0098.
    let state_bad = write_case(
        "state_bad",
        r#"module Main
actor Box
  state Int = 7
  calls bump
end
fn bump(s: Int, _t: Time) : (Int, Int)
  (s + 1, s + 1)
end
fn sneak(b: Box) : Result(Int, SimulationError)
  Actor.state(b)
end
"#,
    )?;
    let out = Command::new(mo_bin())
        .arg("check")
        .arg(&state_bad)
        .output()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("E0098"));

    // 3. Retired `service` and `Simulation.start` produce E0099.
    for (tag, src) in [
        (
            "svc",
            "module Main\nservice\n  state Int = 0\n  tools f\n  token from env \"TOK\"\nend\nfn f(s: Int, _t: Time) : Text\n  \"#{s}\"\nend\n",
        ),
        (
            "sim",
            "module Main\nfn f() : Int\n  _s = Simulation.start(Main)\n  0\nend\n",
        ),
    ] {
        let p = write_case(tag, src)?;
        let out = Command::new(mo_bin()).arg("check").arg(&p).output()?;
        assert_eq!(out.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("E0099"),
            "{tag}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 4. `mo run` rejects api-only and durable-actor-only source and emitted bytecode with E1408.
    for (tag, src) in [
        (
            "api_only",
            "module Main\napi\n  get \"/ok\" ok\nend\nfn ok() : Text\n  \"ok\"\nend\n",
        ),
        (
            "durable_only",
            "module Main\ndurable actor Solo\n  state Int = 0\n  calls ok\nend\nfn ok(s: Int, _t: Time) : Text\n  \"#{s}\"\nend\n",
        ),
        (
            "durable_main_param",
            "module Main\ndurable actor Solo\n  state Int = 0\n  calls tick\nend\nfn tick(s: Int, _t: Time) : (Int, Int)\n  (s + 1, s + 1)\nend\nfn main(solo: Solo) : Int\n  solo.tick\nend\n",
        ),
    ] {
        let p = write_case(tag, src)?;
        let bc = dir.join(format!("{tag}.bc"));
        let run_src = Command::new(mo_bin()).arg("run").arg(&p).output()?;
        assert_eq!(run_src.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&run_src.stderr).contains("E1408"),
            "{tag}: {}",
            String::from_utf8_lossy(&run_src.stderr)
        );

        let emit = Command::new(mo_bin())
            .arg("emit")
            .arg(&p)
            .arg("-o")
            .arg(&bc)
            .output()?;
        assert!(
            emit.status.success(),
            "{tag} emit: {}",
            String::from_utf8_lossy(&emit.stderr)
        );

        let run_bc = Command::new(mo_bin()).arg("run").arg(&bc).output()?;
        assert_eq!(run_bc.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&run_bc.stderr).contains("E1408"),
            "{tag}.bc: {}",
            String::from_utf8_lossy(&run_bc.stderr)
        );
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
