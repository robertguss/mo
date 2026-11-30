//! `mo rewind FILE.motrace` — time-travel debugging CLI and stdio JSON-RPC 2.0 MCP server.

use std::io::{BufRead, Write};

use mo_service::binary::push_json_string;
use mo_service::{JsonValue, find_json_field, parse_json};
use mo_upgrade::rewind::{RewindSession, RewindState, VerifyFixResult, WatchVarResult};
use mo_vm::rewind::{InspectedValue, StepSnapshot};

use crate::cli::Cli;
use crate::fs_util::bytes_to_path;

fn json_escape(out: &mut String, s: &str) {
    push_json_string(out, s);
}

fn span_json(out: &mut String, span: &Option<(String, u32, u32)>) {
    match span {
        Some((file, start, end)) => {
            out.push_str("{\"file\":");
            json_escape(out, file);
            out.push_str(&format!(",\"start\":{start},\"end\":{end}}}"));
        }
        None => out.push_str("null"),
    }
}

fn snapshot_json(snap: &StepSnapshot) -> String {
    let mut out = String::from("{\"step\":");
    out.push_str(&snap.step.to_string());
    out.push_str(",\"function\":");
    json_escape(&mut out, &snap.function_name);
    out.push_str(",\"pc\":");
    out.push_str(&snap.pc.to_string());
    out.push_str(",\"span\":");
    span_json(&mut out, &snap.span);
    out.push_str(",\"finished\":");
    out.push_str(if snap.finished { "true" } else { "false" });
    out.push_str(",\"outcome\":");
    match &snap.outcome {
        Some(o) => json_escape(&mut out, o),
        None => out.push_str("null"),
    }
    out.push_str(",\"host_events_consumed\":");
    out.push_str(&snap.host_events_consumed.to_string());
    out.push_str(",\"frames\":[");
    for (i, f) in snap.frames.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"function\":");
        json_escape(&mut out, &f.function_name);
        out.push_str(",\"pc\":");
        out.push_str(&f.pc.to_string());
        out.push_str(",\"span\":");
        span_json(&mut out, &f.span);
        out.push('}');
    }
    out.push_str("],\"locals\":[");
    for (i, l) in snap.locals.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"name\":");
        json_escape(&mut out, &l.name);
        out.push_str(",\"value\":");
        json_escape(&mut out, &l.value);
        out.push_str(",\"truncated\":");
        out.push_str(if l.truncated { "true" } else { "false" });
        out.push('}');
    }
    out.push_str("]}");
    out
}

fn state_json(state: &RewindState) -> String {
    let mut out = String::from("{\"entry_source\":");
    json_escape(&mut out, &state.entry_source);
    out.push_str(",\"kind\":");
    json_escape(&mut out, &state.kind);
    out.push_str(",\"total_steps\":");
    out.push_str(&state.total_steps.to_string());
    out.push_str(",\"current_step\":");
    out.push_str(&state.current_step.to_string());
    out.push_str(",\"host_event_count\":");
    out.push_str(&state.host_event_count.to_string());
    out.push_str(",\"outcome\":");
    json_escape(&mut out, &state.outcome);
    out.push_str(",\"snapshot\":");
    out.push_str(&snapshot_json(&state.snapshot));
    out.push('}');
    out
}

fn watch_json(result: &WatchVarResult) -> String {
    let mut out = String::from("{\"name\":");
    json_escape(&mut out, &result.name);
    out.push_str(",\"found\":");
    out.push_str(if result.found { "true" } else { "false" });
    out.push_str(",\"step\":");
    out.push_str(&result.step.to_string());
    out.push_str(",\"old_value\":");
    match &result.old_value {
        Some(v) => json_escape(&mut out, v),
        None => out.push_str("null"),
    }
    out.push_str(",\"new_value\":");
    match &result.new_value {
        Some(v) => json_escape(&mut out, v),
        None => out.push_str("null"),
    }
    out.push_str(",\"function\":");
    json_escape(&mut out, &result.function_name);
    out.push_str(",\"span\":");
    span_json(&mut out, &result.span);
    out.push_str(",\"host_events_consumed\":");
    out.push_str(&result.host_events_consumed.to_string());
    out.push('}');
    out
}

fn inspect_json(value: &InspectedValue) -> String {
    let mut out = String::from("{\"path\":");
    json_escape(&mut out, &value.path);
    out.push_str(",\"kind\":");
    json_escape(&mut out, &value.kind);
    out.push_str(",\"summary\":");
    json_escape(&mut out, &value.summary);
    out.push_str(",\"fields\":{");
    for (i, (k, v)) in value.fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        json_escape(&mut out, k);
        out.push(':');
        json_escape(&mut out, v);
    }
    out.push_str("},\"items\":[");
    for (i, item) in value.items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        json_escape(&mut out, item);
    }
    out.push_str("]}");
    out
}

fn verify_json(result: &VerifyFixResult) -> String {
    let mut out = String::from("{\"verdict\":");
    json_escape(&mut out, &result.verdict);
    out.push_str(",\"before_outcome\":");
    json_escape(&mut out, &result.before_outcome);
    out.push_str(",\"after_outcome\":");
    json_escape(&mut out, &result.after_outcome);
    out.push_str(",\"events_consumed\":");
    out.push_str(&result.events_consumed.to_string());
    out.push_str(",\"diagnostics\":[");
    for (i, d) in result.diagnostics.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        json_escape(&mut out, d);
    }
    out.push_str("]}");
    out
}

fn split_inspect(expr: &str) -> (String, Option<String>) {
    match expr.split_once('.') {
        Some((name, rest)) => (name.to_string(), Some(rest.to_string())),
        None => (expr.to_string(), None),
    }
}

fn render_span_text(span: &Option<(String, u32, u32)>) -> String {
    match span {
        Some((file, start, end)) => format!("{file}:{start}..{end}"),
        None => "<no span>".to_string(),
    }
}

fn print_snapshot_text(out: &mut String, snap: &StepSnapshot) {
    out.push_str(&format!(
        "step: {}\nfunction: {} (pc {})\nspan: {}\nfinished: {}\n",
        snap.step,
        snap.function_name,
        snap.pc,
        render_span_text(&snap.span),
        snap.finished
    ));
    if let Some(o) = &snap.outcome {
        out.push_str(&format!("outcome: {o}\n"));
    }
    out.push_str(&format!(
        "host events consumed: {}\n",
        snap.host_events_consumed
    ));
    out.push_str("frames:\n");
    for f in &snap.frames {
        out.push_str(&format!(
            "  at {} (pc {}) {}\n",
            f.function_name,
            f.pc,
            render_span_text(&f.span)
        ));
    }
    out.push_str("locals:\n");
    for l in &snap.locals {
        out.push_str(&format!("  {} = {}\n", l.name, l.value));
    }
}

fn print_state_text(out: &mut String, state: &RewindState) {
    out.push_str(&format!(
        "trace: {}\nkind: {}\noutcome: {}\nsteps: {} of {}\nhost events: {}\n",
        state.entry_source,
        state.kind,
        state.outcome,
        state.current_step,
        state.total_steps,
        state.host_event_count
    ));
    print_snapshot_text(out, &state.snapshot);
}

pub fn run_rewind(cli: &Cli, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    let trace_path = bytes_to_path(cli.file(0)).into_owned();
    let lib_dir = cli.library.as_deref().map(bytes_to_path);
    let mut session = match RewindSession::open(&trace_path, lib_dir.as_deref()) {
        Ok(s) => s,
        Err(msg) => {
            let _ = writeln!(errors, "mo rewind: {msg}");
            return 1;
        }
    };
    if cli.mcp {
        return run_mcp(&mut session, output, errors);
    }

    let mut out = String::new();
    let json = cli.json;
    if let Some(fix) = cli.revised.as_deref() {
        let fix_path = bytes_to_path(fix);
        let result = session.verify_fix(None, Some(fix_path.as_ref()));
        if json {
            out.push_str(&verify_json(&result));
            out.push('\n');
        } else {
            out.push_str(&format!(
                "verdict: {}\nbefore: {}\nafter: {}\nevents consumed: {}\n",
                result.verdict, result.before_outcome, result.after_outcome, result.events_consumed
            ));
        }
        let _ = output.write_all(out.as_bytes());
        return match result.verdict.as_str() {
            "fixed" | "reproduced" => 0,
            _ => 1,
        };
    }
    let mut positioned: Option<StepSnapshot> = None;
    if let Some(step) = cli.rewind_step {
        match session.goto(step) {
            Ok(snap) => positioned = Some(snap),
            Err(msg) => {
                let _ = writeln!(errors, "mo rewind: {msg}");
                return 1;
            }
        }
    } else if let Some(back) = cli.rewind_back {
        match session.back(back) {
            Ok(snap) => positioned = Some(snap),
            Err(msg) => {
                let _ = writeln!(errors, "mo rewind: {msg}");
                return 1;
            }
        }
    }
    if let Some(var) = cli.watch_var.as_deref() {
        let name = String::from_utf8_lossy(var).into_owned();
        match session.watch_var(&name, None) {
            Ok(result) => {
                if json {
                    out.push_str(&watch_json(&result));
                    out.push('\n');
                } else if result.found {
                    out.push_str(&format!(
                        "{} changed at step {}\nold: {}\nnew: {}\nfunction: {}\nspan: {}\n",
                        result.name,
                        result.step,
                        result.old_value.unwrap_or_else(|| "<unset>".to_string()),
                        result.new_value.unwrap_or_else(|| "<unset>".to_string()),
                        result.function_name,
                        render_span_text(&result.span)
                    ));
                } else {
                    out.push_str(&format!("{name} not found at current step\n"));
                }
            }
            Err(msg) => {
                let _ = writeln!(errors, "mo rewind: {msg}");
                return 1;
            }
        }
    } else if let Some(expr) = cli.inspect_expr.as_deref() {
        let text = String::from_utf8_lossy(expr).into_owned();
        let (name, path) = split_inspect(&text);
        match session.inspect(&name, path.as_deref()) {
            Ok(value) => {
                if json {
                    out.push_str(&inspect_json(&value));
                    out.push('\n');
                } else {
                    out.push_str(&format!(
                        "{}: {} = {}\n",
                        if value.path.is_empty() { name } else { text },
                        value.kind,
                        value.summary
                    ));
                    for (k, v) in &value.fields {
                        out.push_str(&format!("  {k}: {v}\n"));
                    }
                    for (i, item) in value.items.iter().enumerate() {
                        out.push_str(&format!("  {i}: {item}\n"));
                    }
                }
            }
            Err(msg) => {
                let _ = writeln!(errors, "mo rewind: {msg}");
                return 1;
            }
        }
    } else if let Some(snap) = positioned {
        if json {
            out.push_str(&snapshot_json(&snap));
            out.push('\n');
        } else {
            print_snapshot_text(&mut out, &snap);
        }
    } else {
        match session.state() {
            Ok(state) => {
                if json {
                    out.push_str(&state_json(&state));
                    out.push('\n');
                } else {
                    print_state_text(&mut out, &state);
                }
            }
            Err(msg) => {
                let _ = writeln!(errors, "mo rewind: {msg}");
                return 1;
            }
        }
    }
    let _ = output.write_all(out.as_bytes());
    0
}

const TOOLS_LIST: &str = concat!(
    "{\"tools\":[",
    "{\"name\":\"rewind_state\",\"description\":\"Trace metadata, current step, call stack, and live locals\",\"inputSchema\":{\"type\":\"object\",\"properties\":{}}},",
    "{\"name\":\"rewind_back\",\"description\":\"Move back N VM instruction steps\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"steps\":{\"type\":\"integer\"}},\"required\":[\"steps\"]}},",
    "{\"name\":\"rewind_goto\",\"description\":\"Move to exact VM instruction step\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"step\":{\"type\":\"integer\"}},\"required\":[\"step\"]}},",
    "{\"name\":\"rewind_watch_var\",\"description\":\"Binary-search the exact step where a local variable last changed\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"name\":{\"type\":\"string\"},\"before_step\":{\"type\":\"integer\"}},\"required\":[\"name\"]}},",
    "{\"name\":\"rewind_inspect\",\"description\":\"Structured inspection of a local or nested path\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"name\":{\"type\":\"string\"},\"path\":{\"type\":\"string\"}},\"required\":[\"name\"]}},",
    "{\"name\":\"rewind_verify_fix\",\"description\":\"Replay the recorded trace against a candidate fixed source\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"candidate_source\":{\"type\":\"string\"},\"candidate_path\":{\"type\":\"string\"}}}}",
    "]}"
);

fn mcp_text_result(id: &str, payload: &str, is_error: bool) -> String {
    let mut out = String::from("{\"jsonrpc\":\"2.0\",\"id\":");
    out.push_str(id);
    out.push_str(",\"result\":{\"content\":[{\"type\":\"text\",\"text\":");
    json_escape(&mut out, payload);
    out.push_str("}],\"isError\":");
    out.push_str(if is_error { "true" } else { "false" });
    out.push_str("}}");
    out
}

fn mcp_result(id: &str, result_json: &str) -> String {
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result_json}}}")
}

fn mcp_error(id: &str, code: i64, message: &str) -> String {
    let mut out =
        format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":{code},\"message\":");
    json_escape(&mut out, message);
    out.push_str("}}");
    out
}

fn json_id_string(id: Option<&JsonValue>) -> String {
    match id {
        Some(JsonValue::Number(n)) => n.clone(),
        Some(JsonValue::String(s)) => {
            let mut out = String::new();
            json_escape(&mut out, s);
            out
        }
        _ => "null".to_string(),
    }
}

fn arg_u64(args: Option<&JsonValue>, key: &str) -> Option<u64> {
    if let Some(JsonValue::Object(entries)) = args
        && let Some(JsonValue::Number(n)) = find_json_field(entries, key)
    {
        return n.parse().ok();
    }
    None
}

fn arg_string(args: Option<&JsonValue>, key: &str) -> Option<String> {
    if let Some(JsonValue::Object(entries)) = args
        && let Some(JsonValue::String(s)) = find_json_field(entries, key)
    {
        return Some(s.clone());
    }
    None
}

fn call_tool(session: &mut RewindSession, name: &str, args: Option<&JsonValue>) -> (String, bool) {
    match name {
        "rewind_state" => match session.state() {
            Ok(state) => (state_json(&state), false),
            Err(m) => (m, true),
        },
        "rewind_back" => {
            let steps = arg_u64(args, "steps").unwrap_or(1);
            match session.back(steps) {
                Ok(snap) => (snapshot_json(&snap), false),
                Err(m) => (m, true),
            }
        }
        "rewind_goto" => {
            let Some(step) = arg_u64(args, "step") else {
                return ("missing required argument: step".to_string(), true);
            };
            match session.goto(step) {
                Ok(snap) => (snapshot_json(&snap), false),
                Err(m) => (m, true),
            }
        }
        "rewind_watch_var" => {
            let Some(var) = arg_string(args, "name") else {
                return ("missing required argument: name".to_string(), true);
            };
            let before = arg_u64(args, "before_step");
            match session.watch_var(&var, before) {
                Ok(result) => (watch_json(&result), false),
                Err(m) => (m, true),
            }
        }
        "rewind_inspect" => {
            let Some(var) = arg_string(args, "name") else {
                return ("missing required argument: name".to_string(), true);
            };
            let path = arg_string(args, "path");
            match session.inspect(&var, path.as_deref()) {
                Ok(value) => (inspect_json(&value), false),
                Err(m) => (m, true),
            }
        }
        "rewind_verify_fix" => {
            let source = arg_string(args, "candidate_source");
            let path = arg_string(args, "candidate_path");
            let pathbuf = path.map(std::path::PathBuf::from);
            let result = session.verify_fix(source.as_deref(), pathbuf.as_deref());
            (verify_json(&result), false)
        }
        other => (format!("unknown tool: {other}"), true),
    }
}

fn run_mcp(session: &mut RewindSession, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            let _ = writeln!(errors, "mo rewind: stdin read failed");
            return 1;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Some(parsed) = parse_json(&line) else {
            let reply = mcp_error("null", -32700, "parse error");
            let _ = writeln!(output, "{reply}");
            let _ = output.flush();
            continue;
        };
        let JsonValue::Object(entries) = &parsed else {
            let reply = mcp_error("null", -32600, "invalid request");
            let _ = writeln!(output, "{reply}");
            let _ = output.flush();
            continue;
        };
        let id = json_id_string(find_json_field(entries, "id"));
        let is_notification = find_json_field(entries, "id").is_none();
        let method = match find_json_field(entries, "method") {
            Some(JsonValue::String(m)) => m.clone(),
            _ => {
                if !is_notification {
                    let reply = mcp_error(&id, -32600, "invalid request");
                    let _ = writeln!(output, "{reply}");
                    let _ = output.flush();
                }
                continue;
            }
        };
        let reply = match method.as_str() {
            "initialize" => Some(mcp_result(
                &id,
                &format!(
                    "{{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"mo-rewind\",\"version\":\"{}\"}}}}",
                    crate::identity::MO_VERSION
                ),
            )),
            "notifications/initialized" | "initialized" => None,
            "ping" => Some(mcp_result(&id, "{}")),
            "tools/list" => Some(mcp_result(&id, TOOLS_LIST)),
            "tools/call" => {
                let params = find_json_field(entries, "params");
                let (tool_name, tool_args) = match params {
                    Some(JsonValue::Object(p)) => {
                        let name = match find_json_field(p, "name") {
                            Some(JsonValue::String(n)) => n.clone(),
                            _ => String::new(),
                        };
                        (name, find_json_field(p, "arguments"))
                    }
                    _ => (String::new(), None),
                };
                let (payload, is_error) = call_tool(session, &tool_name, tool_args);
                Some(mcp_text_result(&id, &payload, is_error))
            }
            other => {
                if other.starts_with("notifications/") {
                    None
                } else {
                    Some(mcp_error(&id, -32601, "method not found"))
                }
            }
        };
        if let Some(reply) = reply
            && !is_notification
        {
            let _ = writeln!(output, "{reply}");
            let _ = output.flush();
        }
    }
    0
}
