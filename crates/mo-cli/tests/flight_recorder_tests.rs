#![forbid(unsafe_code)]

//! End-to-end integration tests for the universal capability flight recorder:
//! `mo run --record`, `mo serve --record`, and `mo replay FILE.motrace [--fix] [--to-test]`.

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
    assert!(magic.starts_with(b"MOTR\x01"), "trace magic");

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

const API_FIXED_SOURCE: &str = r#"module Main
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
      Ok(Api.text_response(200, "recovered"))
  end
end
"#;

struct RunningServer(Child);

impl Drop for RunningServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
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
    let dir = temp_dir("api")?;
    let app = dir.join("app");
    let fixed = dir.join("fixed");
    let data = dir.join("data");
    let recdir = dir.join("rec");
    fs::create_dir_all(&app)?;
    fs::create_dir_all(&fixed)?;
    fs::create_dir_all(&data)?;
    fs::create_dir_all(&recdir)?;
    fs::write(app.join("main.mo"), API_DEFECT_SOURCE)?;
    fs::write(fixed.join("main.mo"), API_FIXED_SOURCE)?;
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
    assert!(bytes.starts_with(b"MOTR\x01"), "trace magic");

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

    let repro = dir.join("repro");
    fs::create_dir_all(&repro)?;
    fs::write(repro.join("main.mo"), API_FIXED_SOURCE)?;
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
