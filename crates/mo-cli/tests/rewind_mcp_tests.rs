#![forbid(unsafe_code)]

//! End-to-end integration tests for `mo rewind FILE.motrace` (time-travel debugging)
//! and its 6-tool stdio JSON-RPC 2.0 MCP server mode (`--mcp`).

use std::error::Error;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn mo_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mo"))
}

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mo-rewind-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

const LOOP_SOURCE: &str = r#"module Main

struct State
  count: Int
  label: Text
end

fn main() : Int
  var total = 0
  for x in [1, 2, 3]
    total = total + x
  end
  total = total + 100
  state = State(count: total, label: "bad")
  assert state == State(count: 999, label: "nope")
  0
end
"#;

const FIXED_SOURCE: &str = r#"module Main

struct State
  count: Int
  label: Text
end

fn main() : Int
  var total = 0
  for x in [1, 2, 3]
    total = total + x
  end
  total = total + 100
  state = State(count: total, label: "bad")
  assert state == State(count: 106, label: "bad")
  0
end
"#;

fn record_loop_trace(dir: &std::path::Path) -> Result<PathBuf, Box<dyn Error>> {
    fs::write(dir.join("main.mo"), LOOP_SOURCE)?;
    let fixed = dir.join("fixed");
    fs::create_dir_all(&fixed)?;
    fs::write(fixed.join("main.mo"), FIXED_SOURCE)?;
    let trace = dir.join("trace.motrace");
    let run = Command::new(mo_bin())
        .args(["run", "--record"])
        .arg(&trace)
        .arg(dir.join("main.mo"))
        .output()?;
    assert_eq!(
        run.status.code(),
        Some(70),
        "defect run exits 70: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(trace.is_file(), "trace written");
    Ok(trace)
}

fn rewind_json(trace: &std::path::Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let out = Command::new(mo_bin())
        .arg("rewind")
        .arg(trace)
        .args(args)
        .output()?;
    assert!(
        out.status.success(),
        "rewind {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}

fn json_number_field(line: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\":");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    rest[..end].parse().ok()
}

fn json_string_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

#[test]
fn rewind_cli_steps_watches_var_inspects_and_verifies_fix() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("cli")?;
    let trace = record_loop_trace(&dir)?;

    let state = rewind_json(&trace, &["--json"])?;
    let total_steps = json_number_field(&state, "total_steps").ok_or("total_steps")?;
    assert!(total_steps > 0, "total_steps > 0: {state}");
    assert_eq!(
        json_number_field(&state, "current_step"),
        Some(total_steps),
        "current_step == total_steps: {state}"
    );
    assert!(
        state.contains("\"name\":\"total\""),
        "locals include total: {state}"
    );
    assert!(
        state.contains("\"name\":\"state\""),
        "locals include state: {state}"
    );

    let before_end = (total_steps - 5).to_string();
    let watch = rewind_json(
        &trace,
        &["--step", &before_end, "--watch-var", "total", "--json"],
    )?;
    assert_eq!(json_string_field(&watch, "name"), Some("total"), "{watch}");
    assert_eq!(json_string_field(&watch, "old_value"), Some("6"), "{watch}");
    assert_eq!(
        json_string_field(&watch, "new_value"),
        Some("106"),
        "{watch}"
    );
    assert_eq!(
        json_string_field(&watch, "function"),
        Some("Main.main"),
        "{watch}"
    );
    let change_step = json_number_field(&watch, "step").ok_or("watch step")?;
    assert!(
        change_step > 0 && change_step < total_steps,
        "step in range: {watch}"
    );

    let inspect = rewind_json(&trace, &["--inspect", "state.label", "--json"])?;
    assert!(
        inspect.contains("\"summary\":\"\\\"bad\\\"\""),
        "state.label inspects to \"bad\": {inspect}"
    );
    assert_eq!(
        json_string_field(&inspect, "kind"),
        Some("Text"),
        "{inspect}"
    );

    let struct_inspect = rewind_json(&trace, &["--inspect", "state", "--json"])?;
    assert!(
        struct_inspect.contains("\"count\":\"106\""),
        "{struct_inspect}"
    );
    assert!(struct_inspect.contains("\"label\":"), "{struct_inspect}");

    let fixed_dir = dir.join("fixed");
    let verdict = rewind_json(
        &trace,
        &[
            "--fix",
            fixed_dir.join("main.mo").to_str().ok_or("utf8")?,
            "--json",
        ],
    )?;
    assert_eq!(
        json_string_field(&verdict, "verdict"),
        Some("fixed"),
        "{verdict}"
    );

    let unfixed_out = Command::new(mo_bin())
        .arg("rewind")
        .arg(&trace)
        .args([
            "--fix",
            dir.join("main.mo").to_str().ok_or("utf8")?,
            "--json",
        ])
        .output()?;
    let stdout = String::from_utf8(unfixed_out.stdout)?;
    assert_eq!(
        json_string_field(&stdout, "verdict"),
        Some("still_fails"),
        "{stdout}"
    );
    assert_eq!(unfixed_out.status.code(), Some(1), "still_fails exits 1");

    let back = rewind_json(&trace, &["--back", "5", "--json"])?;
    assert_eq!(
        json_number_field(&back, "step"),
        Some(total_steps - 5),
        "back 5 lands at total-5: {back}"
    );
    assert!(back.contains("\"finished\":false"), "{back}");

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

fn json_escape_str(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

#[test]
fn rewind_mcp_stdio_all_six_tools() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("mcp")?;
    let trace = record_loop_trace(&dir)?;

    let mut child = Command::new(mo_bin())
        .arg("rewind")
        .arg(&trace)
        .arg("--mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("stdin")?;

    let fixed_json = json_escape_str(FIXED_SOURCE);
    let requests = {
        let mut buf = Vec::new();
        writeln!(
            buf,
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{}}}}"
        )?;
        writeln!(
            buf,
            "{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}}"
        )?;
        writeln!(
            buf,
            "{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}}"
        )?;
        writeln!(
            buf,
            "{{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{{\"name\":\"rewind_state\",\"arguments\":{{}}}}}}"
        )?;
        writeln!(
            buf,
            "{{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{{\"name\":\"rewind_goto\",\"arguments\":{{\"step\":60}}}}}}"
        )?;
        writeln!(
            buf,
            "{{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/call\",\"params\":{{\"name\":\"rewind_back\",\"arguments\":{{\"steps\":10}}}}}}"
        )?;
        writeln!(
            buf,
            "{{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"tools/call\",\"params\":{{\"name\":\"rewind_watch_var\",\"arguments\":{{\"name\":\"total\"}}}}}}"
        )?;
        writeln!(
            buf,
            "{{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/call\",\"params\":{{\"name\":\"rewind_goto\",\"arguments\":{{\"step\":999999}}}}}}"
        )?;
        writeln!(
            buf,
            "{{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"tools/call\",\"params\":{{\"name\":\"rewind_inspect\",\"arguments\":{{\"name\":\"state\",\"path\":\"label\"}}}}}}"
        )?;
        writeln!(
            buf,
            "{{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"tools/call\",\"params\":{{\"name\":\"rewind_verify_fix\",\"arguments\":{{\"candidate_source\":\"{fixed_json}\"}}}}}}"
        )?;
        writeln!(
            buf,
            "{{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"tools/call\",\"params\":{{\"name\":\"rewind_verify_fix\",\"arguments\":{{\"candidate_source\":\"module Main\\nfn main() : Int\\n  stop \\\"boom\\\"\\nend\\n\"}}}}}}"
        )?;
        writeln!(buf, "{{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"ping\"}}")?;
        String::from_utf8(buf)?
    };
    stdin.write_all(requests.as_bytes())?;
    stdin.flush()?;
    drop(stdin);

    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "mcp server exits cleanly: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        11,
        "11 responses (no notification reply): {stdout}"
    );
    for line in &lines {
        assert!(
            line.starts_with("{\"jsonrpc\":\"2.0\""),
            "jsonrpc line: {line}"
        );
    }

    let init = lines[0];
    assert!(init.contains("\"id\":1"), "{init}");
    assert!(
        init.contains("\"protocolVersion\":\"2024-11-05\""),
        "{init}"
    );
    assert!(init.contains("\"name\":\"mo-rewind\""), "{init}");

    let tools = lines[1];
    assert!(tools.contains("\"id\":2"), "{tools}");
    for tool in [
        "rewind_state",
        "rewind_back",
        "rewind_goto",
        "rewind_watch_var",
        "rewind_inspect",
        "rewind_verify_fix",
    ] {
        assert!(tools.contains(tool), "tools/list names {tool}: {tools}");
    }

    let state = lines[2];
    assert!(state.contains("\"id\":3"), "{state}");
    assert!(state.contains("\"isError\":false"), "{state}");
    assert!(state.contains("total_steps"), "{state}");

    let goto = lines[3];
    assert!(goto.contains("\"id\":4"), "{goto}");
    assert!(goto.contains("\\\"step\\\":60"), "goto lands at 60: {goto}");

    let back = lines[4];
    assert!(back.contains("\"id\":5"), "{back}");
    assert!(
        back.contains("\\\"step\\\":50"),
        "back 10 from 60 lands at 50: {back}"
    );

    let watch = lines[5];
    assert!(watch.contains("\"id\":6"), "{watch}");
    assert!(watch.contains("\\\"found\\\":true"), "{watch}");
    assert!(watch.contains("old_value"), "{watch}");

    let clamp = lines[6];
    assert!(clamp.contains("\"id\":7"), "{clamp}");

    let inspect = lines[7];
    assert!(inspect.contains("\"id\":8"), "{inspect}");
    assert!(
        inspect.contains("bad"),
        "inspect state.label yields bad: {inspect}"
    );
    assert!(inspect.contains("\"isError\":false"), "{inspect}");

    let verify_fixed = lines[8];
    assert!(verify_fixed.contains("\"id\":9"), "{verify_fixed}");
    assert!(
        verify_fixed.contains("\\\"verdict\\\":\\\"fixed\\\""),
        "fixed verdict: {verify_fixed}"
    );
    assert!(verify_fixed.contains("\"isError\":false"), "{verify_fixed}");

    let verify_unfixed = lines[9];
    assert!(verify_unfixed.contains("\"id\":10"), "{verify_unfixed}");
    assert!(
        verify_unfixed.contains("\\\"verdict\\\":\\\"still_fails\\\""),
        "still_fails verdict: {verify_unfixed}"
    );

    let ping = lines[10];
    assert!(ping.contains("\"id\":11"), "{ping}");
    assert!(ping.contains("\"result\":{}"), "{ping}");

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
