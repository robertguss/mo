#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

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

#[cfg(unix)]
#[test]
fn motrace_excludes_unaccessed_os_env_writes_mode_0600_and_redacts_to_test()
-> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("redact")?;
    let main_trace = dir.join("main.motrace");
    let cli_dir = dir.join("cli_app");
    fs::create_dir_all(&cli_dir)?;
    let cli_mo = cli_dir.join("main.mo");
    fs::write(
        &cli_mo,
        "module Main\nfn main(env: Env) : Int\n  _k = env.get(\"API_SECRET_KEY\") or \"default\"\n  stop \"boom\"\nend\n",
    )?;
    let run_out = Command::new(mo_bin())
        .args(["run", "--record"])
        .arg(&main_trace)
        .arg(&cli_mo)
        .env("UNRELATED_SECRET_CANARY", "never-serialize-me-999")
        .env("API_SECRET_KEY", "live-api-secret-xyz")
        .output()?;
    assert!(!run_out.status.success());
    let run_mode = fs::metadata(&main_trace)?.permissions().mode() & 0o777;
    assert_eq!(run_mode, 0o600, "run .motrace must be mode 0600");
    let run_bytes = fs::read(&main_trace)?;
    assert!(
        !run_bytes
            .windows(b"never-serialize-me-999".len())
            .any(|w| w == b"never-serialize-me-999"),
        ".motrace must never snapshot process OS env"
    );

    let to_test_out = Command::new(mo_bin())
        .args(["replay", "--to-test", "-o"])
        .arg(&cli_mo)
        .arg(&main_trace)
        .current_dir(&cli_dir)
        .output()?;
    assert_eq!(
        to_test_out.status.code(),
        Some(0),
        "to-test failed: {}",
        String::from_utf8_lossy(&to_test_out.stderr)
    );
    let generated = fs::read_to_string(&cli_mo)?;
    assert!(!generated.contains("live-api-secret-xyz"), "{generated}");
    assert!(generated.contains("<REDACTED>"), "{generated}");

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

const REWIND_INSPECT_SOURCE: &str = r##"module RewindInspect

struct Item
  name: Text
  pair: (Int, Text)
  nums: List(Int)
  tags: Set(Text)
  meta: Map(Text, Int)
  note: Option(Text)
end

fn main(console: Console) : Int
  var acc = 1
  acc = acc + 2
  item = Item(
    name: "box",
    pair: (9, "ok"),
    nums: [10, 20],
    tags: Set.empty.add("a"),
    meta: {"k": 42},
    note: Some("hi")
  )
  console.print("#{acc}:#{item.name}")
  if acc == 3
    stop "rewind-point"
  end
  item.nums.size
end
"##;

const REWIND_FIXED_SOURCE: &str = r##"module RewindInspect

struct Item
  name: Text
  pair: (Int, Text)
  nums: List(Int)
  tags: Set(Text)
  meta: Map(Text, Int)
  note: Option(Text)
end

fn main(console: Console) : Int
  var acc = 1
  acc = acc + 2
  item = Item(
    name: "box",
    pair: (9, "ok"),
    nums: [10, 20],
    tags: Set.empty.add("a"),
    meta: {"k": 42},
    note: Some("hi")
  )
  console.print("#{acc}:#{item.name}")
  if acc == 999
    stop "rewind-point"
  end
  item.nums.size - 2
end
"##;

#[test]
fn mo_rewind_inspects_rich_values_watches_vars_and_verifies_fix() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("rewind-rich")?;
    let src = dir.join("rewind-inspect.mo");
    let fixed_dir = dir.join("fixed");
    fs::create_dir_all(&fixed_dir)?;
    let fixed = fixed_dir.join("rewind-inspect.mo");
    let trace = dir.join("rich.motrace");
    fs::write(&src, REWIND_INSPECT_SOURCE)?;
    fs::write(&fixed, REWIND_FIXED_SOURCE)?;

    let rec = Command::new(mo_bin())
        .args(["run", "--record"])
        .arg(&trace)
        .arg(&src)
        .output()?;
    assert_eq!(rec.status.code(), Some(70));

    let overview = Command::new(mo_bin())
        .args(["rewind"])
        .arg(&trace)
        .output()?;
    assert!(
        overview.status.success(),
        "{}",
        String::from_utf8_lossy(&overview.stderr)
    );
    let ov_text = String::from_utf8(overview.stdout)?;
    assert!(
        ov_text.contains("outcome:") && ov_text.contains("locals:"),
        "{ov_text}"
    );

    let ov_json = Command::new(mo_bin())
        .args(["rewind", "--json"])
        .arg(&trace)
        .output()?;
    assert!(ov_json.status.success());
    assert!(String::from_utf8(ov_json.stdout)?.contains("\"total_steps\":"));

    for expr in [
        "item",
        "item.name",
        "item.pair",
        "item.pair.0",
        "item.nums",
        "item.nums.1",
        "item.tags",
        "item.meta",
        "item.meta.k",
        "item.note",
    ] {
        let insp = Command::new(mo_bin())
            .args(["rewind", "--inspect", expr])
            .arg(&trace)
            .output()?;
        assert!(
            insp.status.success(),
            "inspect {expr} failed: {}",
            String::from_utf8_lossy(&insp.stderr)
        );
        let insp_json = Command::new(mo_bin())
            .args(["rewind", "--json", "--inspect", expr])
            .arg(&trace)
            .output()?;
        assert!(insp_json.status.success(), "inspect json {expr}");
    }

    let watch = Command::new(mo_bin())
        .args(["rewind", "--watch-var", "acc"])
        .arg(&trace)
        .output()?;
    assert!(
        watch.status.success(),
        "{}",
        String::from_utf8_lossy(&watch.stderr)
    );
    let watch_json = Command::new(mo_bin())
        .args(["rewind", "--json", "--watch-var", "acc"])
        .arg(&trace)
        .output()?;
    assert!(watch_json.status.success());

    let back = Command::new(mo_bin())
        .args(["rewind", "--back", "1"])
        .arg(&trace)
        .output()?;
    assert!(back.status.success());
    let step = Command::new(mo_bin())
        .args(["rewind", "--json", "--step", "1"])
        .arg(&trace)
        .output()?;
    assert!(step.status.success());

    let fix_txt = Command::new(mo_bin())
        .args(["rewind", "--fix"])
        .arg(&fixed)
        .arg(&trace)
        .output()?;
    assert!(
        fix_txt.status.success(),
        "{}",
        String::from_utf8_lossy(&fix_txt.stderr)
    );
    assert!(String::from_utf8(fix_txt.stdout)?.contains("verdict: fixed"));

    let fix_json = Command::new(mo_bin())
        .args(["rewind", "--json", "--fix"])
        .arg(&fixed)
        .arg(&trace)
        .output()?;
    assert!(fix_json.status.success());
    assert!(String::from_utf8(fix_json.stdout)?.contains("\"verdict\":\"fixed\""));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
