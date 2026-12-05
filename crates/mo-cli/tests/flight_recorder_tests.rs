#![forbid(unsafe_code)]

mod support;

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "mo-flight-recorder-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[test]
fn exported_trace_replays_sensitive_options_and_scrubs_forwarded_values()
-> Result<(), Box<dyn Error>> {
    use mo_host::trace::{
        RecordedHttpRequest, TraceBoundaryEvent, TraceEventResult, decode_trace, encode_trace,
        redact_http_trace_bytes,
    };

    let dir = temp_dir("export-options")?;
    let source = dir.join("main.mo");
    let raw = dir.join("raw.motrace");
    let exported = dir.join("export.motrace");
    fs::write(
        &source,
        r#"module Main

fn main(env: Env, console: Console) : Int
  token = env.get("TEST_TOKEN") or stop "missing token"
  console.print(token)
  case env.get("UNSET_SECRET")
    Some(_): 1
    None: 0
  end
end
"#,
    )?;
    let token = "fixture-\"value\"";
    let xsrf = "fixture-xsrf-value";
    let run = Command::new(mo_bin())
        .args(["run", "--record"])
        .arg(&raw)
        .arg(&source)
        .env("TEST_TOKEN", token)
        .env_remove("UNSET_SECRET")
        .output()?;
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );

    let mut trace = decode_trace(&fs::read(&raw)?)?;
    trace.args.push(xsrf.to_owned());
    trace.http_request = Some(RecordedHttpRequest {
        method: "GET".into(),
        target: "/".into(),
        body: xsrf.as_bytes().into(),
        headers: vec![
            ("X-Xsrf-Token".into(), xsrf.into()),
            ("X-Forwarded".into(), xsrf.into()),
        ],
    });
    let (text, display) = trace
        .events
        .iter()
        .find_map(|e| match e {
            TraceBoundaryEvent::HostOp {
                op,
                args_saved,
                args_display,
                ..
            } if *op == mo_def::HostOpId::ConsolePrint as u32 => {
                Some((args_saved[1].clone(), args_display[1].clone()))
            }
            _ => None,
        })
        .ok_or("missing recorded console argument")?;
    trace.events.insert(
        0,
        TraceBoundaryEvent::ActorCall {
            seq: 0,
            descriptor: 0,
            tool: 0,
            tool_name: "fixture".into(),
            args_saved: vec![text.clone()],
            args_display: vec![display.clone()],
            status: 0,
            reply_saved: Some(text),
            reply_display: display,
        },
    );
    let input = encode_trace(&trace)?;
    let bytes = redact_http_trace_bytes(&input).ok_or("expected export")?;
    let searchable = String::from_utf8_lossy(&bytes);
    for secret in [xsrf, token, "fixture-\\\"value\\\""] {
        assert!(!searchable.contains(secret));
    }
    let mut clean = decode_trace(&bytes)?;
    let TraceBoundaryEvent::ActorCall {
        args_saved,
        args_display,
        reply_saved,
        reply_display,
        ..
    } = clean.events.remove(0)
    else {
        return Err("expected actor call".into());
    };
    assert_eq!(args_display[0], "\"<REDACTED>\"");
    assert_eq!(args_display[0], reply_display);
    assert_eq!(Some(&args_saved[0]), reply_saved.as_ref());
    fs::write(&exported, encode_trace(&clean)?)?;
    let replay = Command::new(mo_bin())
        .arg("replay")
        .arg(exported)
        .output()?;
    assert!(
        replay.status.success(),
        "{} {}",
        String::from_utf8_lossy(&replay.stdout),
        String::from_utf8_lossy(&replay.stderr)
    );

    fs::write(&raw, &input)?;
    let generated = Command::new(mo_bin())
        .args(["replay", "--to-test"])
        .arg(&raw)
        .output()?;
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let block = std::str::from_utf8(&generated.stdout)?;
    assert!(block.contains("\"TEST_TOKEN\": \"<REDACTED>\""), "{block}");
    assert!(!block.contains("UNSET_SECRET"));

    let dest = dir.join("generated.mo");
    let original = fs::read_to_string(&source)?;
    fs::write(&source, format!("{original}\n## fixture: {xsrf}\n"))?;
    let refused = Command::new(mo_bin())
        .args(["replay", "--to-test", "-o"])
        .arg(&dest)
        .arg(&raw)
        .output()?;
    assert!(!refused.status.success());
    assert!(!dest.exists());
    fs::write(&source, original)?;

    let mut large = trace.clone();
    large
        .env
        .extend((0..70).map(|i| (format!("KEY_{i}"), format!("value_{i}"))));
    assert!(redact_http_trace_bytes(&encode_trace(&large)?).is_none());

    let some = trace
        .events
        .iter()
        .find_map(|e| match e {
            TraceBoundaryEvent::HostOp {
                result: TraceEventResult::Saved(bytes),
                result_display,
                ..
            } if result_display.starts_with("Some(") => Some(bytes.clone()),
            _ => None,
        })
        .ok_or("missing Some")?;
    if let TraceBoundaryEvent::ActorCall { reply_saved, .. } = &mut trace.events[0] {
        *reply_saved = Some(some);
    }
    fs::write(&raw, encode_trace(&trace)?)?;
    assert!(redact_http_trace_bytes(&fs::read(&raw)?).is_none());
    let refused = Command::new(mo_bin())
        .args(["replay", "--to-test"])
        .arg(&raw)
        .output()?;
    assert!(!refused.status.success());
    assert!(refused.stdout.is_empty());
    fs::remove_dir_all(dir)?;
    Ok(())
}
fn json_string_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn verdict_of(stdout: &str) -> Option<&str> {
    stdout
        .lines()
        .find(|l| l.contains("\"record\":\"trace-replay\""))
        .and_then(|l| json_string_field(l, "verdict"))
}

const MAIN_DEFECT_SOURCE: &str = r#"module Main

fn main(args: Args, env: Env, files: Files, clock: Clock) : Int
  content = files.read_text("input.txt")
  _now = clock.now
  _mode = env.get("MODE")
  case content
    Ok(c):
      if c == "hello" and args.list.size == 1
        0
      else
        stop "bad input"
      end
    Error(_e):
      stop "missing input"
  end
end
"#;

const MAIN_FIXED_SOURCE: &str = r#"module Main

fn main(args: Args, env: Env, files: Files, clock: Clock) : Int
  content = files.read_text("input.txt")
  _now = clock.now
  _mode = env.get("MODE")
  case content
    Ok(c):
      if c == "hello" and args.list.size == 1
        0
      else
        0
      end
    Error(_e):
      2
  end
end
"#;

#[test]
fn record_and_replay_main_with_files_clock_env_and_defect() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("main")?;
    let app = dir.join("app");
    let fixed = dir.join("fixed");
    let root = dir.join("root");
    fs::create_dir_all(&app)?;
    fs::create_dir_all(&fixed)?;
    fs::create_dir_all(&root)?;
    fs::write(app.join("main.mo"), MAIN_DEFECT_SOURCE)?;
    fs::write(fixed.join("main.mo"), MAIN_FIXED_SOURCE)?;
    fs::write(root.join("input.txt"), "wrong")?;

    let trace = dir.join("trace.motrace");
    let run = Command::new(mo_bin())
        .args([
            "run",
            "--root",
            root.to_str().ok_or("utf8")?,
            "--record",
            trace.to_str().ok_or("utf8")?,
        ])
        .arg(app.join("main.mo"))
        .arg("arg1")
        .output()?;
    assert_eq!(
        run.status.code(),
        Some(70),
        "defect run exits 70: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(trace.is_file(), "trace written");
    let magic = fs::read(&trace)?;
    assert!(magic.starts_with(b"MOTR\x02"), "trace magic");

    fs::remove_file(root.join("input.txt"))?;

    let replay = Command::new(mo_bin())
        .args(["replay", "--json"])
        .arg(&trace)
        .current_dir(&app)
        .output()?;
    assert_eq!(
        replay.status.code(),
        Some(0),
        "replay reproduced exits 0: {}",
        String::from_utf8_lossy(&replay.stderr)
    );
    let stdout = String::from_utf8(replay.stdout)?;
    assert_eq!(verdict_of(&stdout), Some("reproduced"), "stdout:\n{stdout}");

    fs::write(app.join("main.mo"), MAIN_FIXED_SOURCE)?;
    let divergent = Command::new(mo_bin())
        .args(["replay", "--json"])
        .arg(&trace)
        .output()?;
    assert_eq!(divergent.status.code(), Some(1), "diverged replay exits 1");

    let fix = Command::new(mo_bin())
        .args(["replay", "--json", "--fix"])
        .arg(fixed.join("main.mo"))
        .arg(&trace)
        .current_dir(&app)
        .output()?;
    let stdout = String::from_utf8(fix.stdout)?;
    assert_eq!(
        verdict_of(&stdout),
        Some("fixed"),
        "fixed verdict stdout:\n{stdout} stderr: {}",
        String::from_utf8_lossy(&fix.stderr)
    );
    assert_eq!(fix.status.code(), Some(0));

    let repro = dir.join("repro");
    fs::create_dir_all(&repro)?;
    fs::write(repro.join("main.mo"), MAIN_FIXED_SOURCE)?;
    let gen_out = Command::new(mo_bin())
        .args([
            "replay",
            "--fix",
            fixed.join("main.mo").to_str().ok_or("utf8")?,
            "--to-test",
            "-o",
        ])
        .arg(repro.join("main.mo"))
        .arg(&trace)
        .current_dir(&app)
        .output()?;
    assert_eq!(
        gen_out.status.code(),
        Some(0),
        "to-test generation: {}",
        String::from_utf8_lossy(&gen_out.stderr)
    );
    let generated = fs::read_to_string(repro.join("main.mo"))?;
    assert!(generated.contains("test \"replay main\""), "{generated}");
    assert!(generated.contains("Args.of([\"arg1\"])"), "{generated}");
    assert!(
        generated.contains("\"input.txt\": \"wrong\""),
        "{generated}"
    );

    let test = Command::new(mo_bin())
        .args(["test"])
        .arg(repro.join("main.mo"))
        .output()?;
    let test_stdout = String::from_utf8_lossy(&test.stdout);
    assert!(
        test.status.success(),
        "generated regression test passes: {test_stdout} {}",
        String::from_utf8_lossy(&test.stderr)
    );
    assert!(
        test_stdout.contains("1 passed, 0 failed, 0 stopped"),
        "{test_stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

const API_DEFECT_SOURCE: &str = r#"module Main
use Api

enum ApiError
  Broken
end

api
  port 8080
  get "/ok" handle_ok
  get "/boom" handle_boom
  status Broken = 500
end

fn handle_ok(env: Env) : Result(Api.Response, ApiError)
  mode = env.get("MODE") or "none"
  Ok(Api.text_response(200, mode))
end

fn handle_boom(files: Files) : Result(Api.Response, ApiError)
  content = files.read_text("data.txt")
  case content
    Ok(c):
      Ok(Api.text_response(200, c))
    Error(_e):
      stop "data file vanished"
  end
end
"#;

struct RunningServer(Child);

impl Drop for RunningServer {
    fn drop(&mut self) {
        let _ = support::stop_server(&mut self.0);
    }
}

fn http_get(port: u16, target: &str) -> Result<String, Box<dyn Error>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.write_all(
        format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").as_bytes(),
    )?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn response_status(response: &str) -> Option<u16> {
    let line = response.lines().next()?;
    line.split_whitespace().nth(1)?.parse().ok()
}

#[test]
fn serve_api_records_5xx_and_defect_motrace_and_replays_to_test() -> Result<(), Box<dyn Error>> {
    record_and_replay_api(false)
}

#[test]
fn api_replay_uses_the_recorded_actor_reply() -> Result<(), Box<dyn Error>> {
    record_and_replay_api(true)
}

fn record_and_replay_api(with_actor: bool) -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("api")?;
    let app = dir.join("app");
    let fixed = dir.join("fixed");
    let data = dir.join("data");
    let recdir = dir.join("rec");
    fs::create_dir_all(&app)?;
    fs::create_dir_all(&fixed)?;
    fs::create_dir_all(&data)?;
    fs::create_dir_all(&recdir)?;
    let refusal = r#"stop "data file vanished""#;
    let recovery = r#"Ok(Api.text_response(200, "recovered"))"#;
    let source = if with_actor {
        API_DEFECT_SOURCE
            .replace(
                "enum ApiError",
                "actor Counter\n  state Int = 0\n  calls bump\nend\n\nfn bump(value: Int, _at: Time) : (Int, Int)\n  (value + 1, value + 1)\nend\n\nenum ApiError",
            )
            .replace("  port 8080\n", "  port 8080\n  actor counter: Counter\n")
            .replace("handle_boom(files: Files)", "handle_boom(counter: Counter, files: Files)")
            .replace(refusal, r#"stop "data file vanished at #{counter.bump}""#)
    } else {
        API_DEFECT_SOURCE.to_string()
    };
    let fixed_source = if with_actor {
        source.replace(
            r#"stop "data file vanished at #{counter.bump}""#,
            r#"Ok(Api.text_response(200, "recovered at #{counter.bump}"))"#,
        )
    } else {
        source.replace(refusal, recovery)
    };
    fs::write(app.join("main.mo"), source)?;
    fs::write(fixed.join("main.mo"), &fixed_source)?;
    fs::write(data.join("data.txt"), "filecontent")?;

    let ready = dir.join("ready.json");
    let mut command = Command::new(mo_bin());
    command
        .args(["serve", "--record"])
        .arg(&recdir)
        .args(["--port", "0", "--ready-file"])
        .arg(&ready)
        .args(["--data"])
        .arg(&data)
        .arg(app.join("main.mo"))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut server = RunningServer(command.spawn()?);
    let deadline = Instant::now() + Duration::from_secs(15);
    let ready_json = loop {
        if let Ok(json) = fs::read_to_string(&ready) {
            break json;
        }
        assert!(
            server.0.try_wait()?.is_none(),
            "server exited before publishing readiness"
        );
        assert!(Instant::now() < deadline, "timed out waiting for readiness");
        std::thread::sleep(Duration::from_millis(20));
    };
    let port: u16 = ready_json
        .split_once("\"port\":")
        .and_then(|(_, rest)| rest.split_once(','))
        .ok_or("missing port")?
        .0
        .parse()?;

    let ok = http_get(port, "/ok")?;
    assert_eq!(response_status(&ok), Some(200), "ok response: {ok}");
    assert!(
        fs::read_dir(&recdir)?.next().is_none(),
        "200 responses record nothing"
    );

    fs::remove_file(data.join("data.txt"))?;
    let boom = http_get(port, "/boom")?;
    assert_eq!(response_status(&boom), Some(500), "boom response: {boom}");

    let deadline = Instant::now() + Duration::from_secs(5);
    let trace_path = loop {
        let found: Vec<PathBuf> = fs::read_dir(&recdir)?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "motrace"))
            .collect();
        if let Some(p) = found.first() {
            break p.clone();
        }
        assert!(Instant::now() < deadline, "no .motrace written");
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(server);

    let bytes = fs::read(&trace_path)?;
    assert!(bytes.starts_with(b"MOTR\x02"), "trace magic");
    let trace = mo_host::trace::decode_trace(&bytes)?;
    assert_eq!(
        trace.events.iter().any(|event| matches!(
            event,
            mo_host::trace::TraceBoundaryEvent::ActorCall {
                status: 0, reply_saved: Some(reply), ..
            } if !reply.is_empty()
        )),
        with_actor
    );

    let replay = Command::new(mo_bin())
        .args(["replay", "--json"])
        .arg(&trace_path)
        .current_dir(&app)
        .output()?;
    let stdout = String::from_utf8(replay.stdout)?;
    assert_eq!(
        verdict_of(&stdout),
        Some("reproduced"),
        "stdout:\n{stdout} stderr: {}",
        String::from_utf8_lossy(&replay.stderr)
    );
    assert_eq!(replay.status.code(), Some(0));

    let fix = Command::new(mo_bin())
        .args(["replay", "--json", "--fix"])
        .arg(fixed.join("main.mo"))
        .arg(&trace_path)
        .current_dir(&app)
        .output()?;
    let stdout = String::from_utf8(fix.stdout)?;
    assert_eq!(verdict_of(&stdout), Some("fixed"), "stdout:\n{stdout}");
    assert_eq!(fix.status.code(), Some(0));
    if with_actor {
        fs::remove_dir_all(dir)?;
        return Ok(());
    }

    let repro = dir.join("repro");
    fs::create_dir_all(&repro)?;
    fs::write(repro.join("main.mo"), fixed_source)?;
    let gen_out = Command::new(mo_bin())
        .args([
            "replay",
            "--fix",
            fixed.join("main.mo").to_str().ok_or("utf8")?,
            "--to-test",
            "-o",
        ])
        .arg(repro.join("main.mo"))
        .arg(&trace_path)
        .current_dir(&app)
        .output()?;
    assert_eq!(
        gen_out.status.code(),
        Some(0),
        "to-test generation: {}",
        String::from_utf8_lossy(&gen_out.stderr)
    );
    let generated = fs::read_to_string(repro.join("main.mo"))?;
    assert!(
        generated.contains("test \"replay api main\""),
        "{generated}"
    );
    assert!(generated.contains("ApiTest.send(Main,"), "{generated}");

    let test = Command::new(mo_bin())
        .args(["test"])
        .arg(repro.join("main.mo"))
        .output()?;
    let test_stdout = String::from_utf8_lossy(&test.stdout);
    assert!(
        test.status.success(),
        "generated api regression test passes: {test_stdout} {}",
        String::from_utf8_lossy(&test.stderr)
    );
    assert!(
        test_stdout.contains("1 passed, 0 failed, 0 stopped"),
        "{test_stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[cfg(unix)]
#[test]
fn motrace_excludes_unaccessed_os_env_writes_mode_0600_and_redacts_to_test()
-> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("redact")?;
    let app = dir.join("app");
    fs::create_dir_all(&app)?;
    let main_mo = app.join("main.mo");
    fs::write(
        &main_mo,
        r#"module Main
use Api

api
  port 0
  get "/fail" fail_route
end

fn fail_route(env: Env) : Api.Response
  _k = env.get("API_SECRET_KEY") or "default"
  stop "boom"
end
"#,
    )?;

    let main_trace = dir.join("main.motrace");
    let cli_dir = dir.join("cli_app");
    fs::create_dir_all(&cli_dir)?;
    let cli_mo = cli_dir.join("main.mo");
    fs::write(
        &cli_mo,
        "module Main\nfn main(env: Env) : Int\n  _k = env.get(\"MODE\")\n  0\nend\n",
    )?;
    let run_out = Command::new(mo_bin())
        .args(["run", "--record"])
        .arg(&main_trace)
        .arg(&cli_mo)
        .env("UNRELATED_SECRET_CANARY", "never-serialize-me-999")
        .output()?;
    assert!(run_out.status.success());
    let run_mode = fs::metadata(&main_trace)?.permissions().mode() & 0o777;
    assert_eq!(run_mode, 0o600, "run .motrace must be mode 0600");
    let run_bytes = fs::read(&main_trace)?;
    assert!(
        !run_bytes
            .windows(b"never-serialize-me-999".len())
            .any(|w| w == b"never-serialize-me-999"),
        ".motrace must never snapshot process OS env"
    );

    let rec_dir = dir.join("rec");
    fs::create_dir_all(&rec_dir)?;
    let ready = dir.join("ready.json");
    let mut cmd = Command::new(mo_bin());
    cmd.args(["serve", "--record"])
        .arg(&rec_dir)
        .args(["--port", "0", "--ready-file"])
        .arg(&ready)
        .args(["--data"])
        .arg(&dir)
        .arg(&main_mo)
        .env("UNRELATED_SECRET_CANARY", "never-serialize-me-999")
        .env("API_SECRET_KEY", "live-api-secret-xyz")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut server = RunningServer(cmd.spawn()?);
    let deadline = Instant::now() + Duration::from_secs(15);
    let ready_json = loop {
        if let Ok(j) = fs::read_to_string(&ready) {
            break j;
        }
        assert!(server.0.try_wait()?.is_none());
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    };
    let port: u16 = ready_json
        .split_once("\"port\":")
        .and_then(|(_, rest)| rest.split_once(','))
        .ok_or("missing port")?
        .0
        .parse()?;

    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.write_all(
        b"GET /fail HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer hdr-secret-abc\r\nConnection: close\r\n\r\n",
    )?;
    let mut resp_buf = Vec::new();
    stream.read_to_end(&mut resp_buf)?;
    assert_eq!(
        response_status(&String::from_utf8_lossy(&resp_buf)),
        Some(500)
    );

    let trace_path = loop {
        let found: Vec<PathBuf> = fs::read_dir(&rec_dir)?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "motrace"))
            .collect();
        if let Some(p) = found.first() {
            break p.clone();
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(server);

    let srv_mode = fs::metadata(&trace_path)?.permissions().mode() & 0o777;
    assert_eq!(srv_mode, 0o600, "serve .motrace must be mode 0600");
    let srv_bytes = fs::read(&trace_path)?;
    assert!(
        !srv_bytes
            .windows(b"never-serialize-me-999".len())
            .any(|w| w == b"never-serialize-me-999"),
        "serve .motrace must never dump process OS env"
    );

    let to_test_out = Command::new(mo_bin())
        .args(["replay", "--to-test", "-o"])
        .arg(&main_mo)
        .arg(&trace_path)
        .current_dir(&app)
        .output()?;
    assert_eq!(
        to_test_out.status.code(),
        Some(0),
        "to-test failed: {}",
        String::from_utf8_lossy(&to_test_out.stderr)
    );
    let generated = fs::read_to_string(&main_mo)?;
    assert!(!generated.contains("hdr-secret-abc"), "{generated}");
    assert!(!generated.contains("live-api-secret-xyz"), "{generated}");
    assert!(generated.contains("<REDACTED>"), "{generated}");

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
