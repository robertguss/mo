use std::fmt::Write as _;
use std::path::Path;

use mo_heap::print::format_time;

use crate::recovery::RECOVERY_EPOCH;

use super::inputs::format_mo_duration;
use super::{StatechartReport, StatechartStep, StatechartViolation};

pub fn render_statechart_text(report: &StatechartReport) -> String {
    let mut out = String::new();
    let kind = if report.is_durable {
        "durable actor"
    } else {
        "actor"
    };
    let _ = writeln!(
        out,
        "{kind} {}.{} — {} concrete states, {} projected states, {} transitions, depth {}{}",
        report.module_name,
        report.actor_name,
        report.concrete_states,
        report.projected_states,
        report.transitions,
        report.max_depth_reached,
        if report.truncated { " (truncated)" } else { "" }
    );
    out.push('\n');
    out.push_str(&report.mermaid);
    if let Some(ref v) = report.violation {
        out.push('\n');
        let _ = writeln!(out, "VIOLATION ({}): {}", v.kind, v.detail);
        let _ = writeln!(out, "Shortest counterexample ({} steps):", v.trace.len());
        for (idx, step) in v.trace.iter().enumerate() {
            let mut ts = String::new();
            format_time(&mut ts, step.now_us);
            if step.is_timer {
                let _ = writeln!(
                    out,
                    "  {}. advance {} -> timer {} @ {ts}",
                    idx + 1,
                    format_mo_duration(step.duration_us),
                    step.name
                );
            } else {
                let reply = step.reply_display.as_deref().unwrap_or("<failed>");
                let _ = writeln!(
                    out,
                    "  {}. {}({}) -> {} @ {ts}",
                    idx + 1,
                    step.name,
                    step.args_display.join(", "),
                    reply
                );
            }
        }
    }
    out
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn render_statechart_error_json(msg: &str) -> String {
    let mut out = String::from("{\"record\":\"error\",\"command\":\"statechart\",\"message\":");
    push_json_str(&mut out, msg);
    out.push_str("}\n");
    out
}

fn push_violation_json(out: &mut String, v: &StatechartViolation) {
    out.push_str("{\"kind\":");
    push_json_str(out, &v.kind);
    out.push_str(",\"promise\":");
    match &v.promise_name {
        Some(p) => push_json_str(out, p),
        None => out.push_str("null"),
    }
    let _ = write!(out, ",\"condition_line\":{}", v.condition_line);
    out.push_str(",\"condition\":");
    match &v.condition_text {
        Some(c) => push_json_str(out, c),
        None => out.push_str("null"),
    }
    out.push_str(",\"detail\":");
    push_json_str(out, &v.detail);
    out.push_str(",\"violated_node\":");
    push_json_str(out, &v.violated_node);
    out.push_str(",\"trace\":[");
    for (i, s) in v.trace.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"timer\":");
        out.push_str(if s.is_timer { "true" } else { "false" });
        out.push_str(",\"name\":");
        push_json_str(out, &s.name);
        out.push_str(",\"args\":[");
        for (j, a) in s.args_display.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            push_json_str(out, a);
        }
        let _ = write!(
            out,
            "],\"duration_us\":{},\"now_us\":{}",
            s.duration_us, s.now_us
        );
        out.push_str(",\"reply\":");
        match &s.reply_display {
            Some(r) => push_json_str(out, r),
            None => out.push_str("null"),
        }
        out.push('}');
    }
    out.push_str("]}");
}

pub fn render_statechart_json(report: &StatechartReport) -> String {
    let mut out = String::from("{\"record\":\"statechart\",\"actor\":");
    push_json_str(&mut out, &report.actor_name);
    out.push_str(",\"module\":");
    push_json_str(&mut out, &report.module_name);
    let _ = write!(
        out,
        ",\"durable\":{},\"concrete_states\":{},\"projected_states\":{},\"transitions\":{},\"max_depth_reached\":{},\"truncated\":{},\"nodes\":[",
        report.is_durable,
        report.concrete_states,
        report.projected_states,
        report.transitions,
        report.max_depth_reached,
        report.truncated
    );
    for (i, n) in report.nodes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"id\":");
        push_json_str(&mut out, &n.id);
        out.push_str(",\"label\":");
        push_json_str(&mut out, &n.label);
        let _ = write!(
            out,
            ",\"concrete_count\":{},\"violated\":{}}}",
            n.concrete_count, n.violated
        );
    }
    out.push_str("],\"edges\":[");
    for (i, e) in report.edges.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"from\":");
        push_json_str(&mut out, &e.from);
        out.push_str(",\"to\":");
        push_json_str(&mut out, &e.to);
        out.push_str(",\"label\":");
        push_json_str(&mut out, &e.label);
        out.push('}');
    }
    out.push_str("],\"mermaid\":");
    push_json_str(&mut out, &report.mermaid);
    out.push_str(",\"violation\":");
    match &report.violation {
        None => out.push_str("null"),
        Some(v) => push_violation_json(&mut out, v),
    }
    out.push_str("}\n");
    out
}

pub(super) fn module_name_for_path(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let mut name = String::new();
    for part in stem.split(|c: char| !c.is_ascii_alphanumeric()) {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            if name.is_empty() && !first.is_ascii_alphabetic() {
                name.push_str("Repro");
            }
            name.push(first.to_ascii_uppercase());
            for ch in chars {
                name.push(ch.to_ascii_lowercase());
            }
        }
    }
    if name.is_empty() { None } else { Some(name) }
}

fn rewrite_module_header(source: &str, dest_path: Option<&Path>) -> String {
    let Some(target_mod) = dest_path.and_then(module_name_for_path) else {
        return source.to_string();
    };
    let mut out = String::with_capacity(source.len() + 16);
    let mut replaced = false;
    for line in source.split_inclusive('\n') {
        if !replaced && line.starts_with("module ") {
            let nl = if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            let _ = write!(out, "module {target_mod}{nl}");
            replaced = true;
        } else {
            out.push_str(line);
        }
    }
    out
}

fn ident_referenced(expr: &str, ident: &str) -> bool {
    let bytes = expr.as_bytes();
    let needle = ident.as_bytes();
    let is_id = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    let mut in_str = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(needle) {
            let before_ok = i == 0 || !is_id(bytes[i - 1]) && bytes[i - 1] != b'.';
            let after_idx = i + needle.len();
            let after_ok = after_idx == bytes.len() || !is_id(bytes[after_idx]);
            if before_ok && after_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn format_send_call(actor_name: &str, step: &StatechartStep, use_bound_params: &[bool]) -> String {
    let mut call = format!("Actor.send(__sc_actor, {actor_name}.{}", step.name);
    for (idx, arg_lit) in step.args_mo.iter().enumerate() {
        if use_bound_params.get(idx).copied().unwrap_or(false) {
            let _ = write!(call, ", {}", step.param_names[idx]);
        } else {
            let _ = write!(call, ", {arg_lit}");
        }
    }
    call.push(')');
    call
}

fn emit_violation_last_step(
    out: &mut String,
    actor_name: &str,
    step: &StatechartStep,
    v: &StatechartViolation,
) {
    let mut ts = String::new();
    format_time(&mut ts, step.now_us);
    if step.is_timer {
        let Some(ref cond) = v.condition_text else {
            let _ = writeln!(
                out,
                "  Actor.advance(__sc_actor, {})",
                format_mo_duration(step.duration_us)
            );
            out.push_str("  assert false\n");
            return;
        };
        if ident_referenced(cond, "before") {
            out.push_str("  before = Actor.state(__sc_actor) or stop \"state\"\n");
        }
        if ident_referenced(cond, "now") {
            let _ = writeln!(out, "  now = Time.parse(\"{ts}\") or stop \"time\"");
        }
        let _ = writeln!(
            out,
            "  Actor.advance(__sc_actor, {})",
            format_mo_duration(step.duration_us)
        );
        if ident_referenced(cond, "after") {
            out.push_str("  after = Actor.state(__sc_actor) or stop \"state\"\n");
        }
        let _ = writeln!(out, "  assert ({cond})");
        return;
    }

    if step.handler_failed {
        let call = format_send_call(actor_name, step, &[]);
        let _ = writeln!(out, "  assert {call} is Ok(_)");
        return;
    }

    let Some(ref cond) = v.condition_text else {
        let call = format_send_call(actor_name, step, &[]);
        let _ = writeln!(out, "  _ = {call}");
        out.push_str("  assert false\n");
        return;
    };

    let reserved = |name: &str| {
        matches!(
            name,
            "before" | "after" | "now" | "reply" | "__sc_actor" | "__sc_step_last"
        )
    };
    let mut bound = vec![false; step.args_mo.len()];
    for (idx, (pname, arg_lit)) in step.param_names.iter().zip(step.args_mo.iter()).enumerate() {
        if !pname.is_empty()
            && !pname.starts_with('_')
            && !reserved(pname)
            && ident_referenced(cond, pname)
        {
            let _ = writeln!(out, "  {pname} = {arg_lit}");
            bound[idx] = true;
        }
    }
    if ident_referenced(cond, "before") {
        out.push_str("  before = Actor.state(__sc_actor) or stop \"state\"\n");
    }
    if ident_referenced(cond, "now") {
        let _ = writeln!(out, "  now = Time.parse(\"{ts}\") or stop \"time\"");
    }
    let call = format_send_call(actor_name, step, &bound);
    let _ = writeln!(out, "  __sc_step_last = {call}");
    if ident_referenced(cond, "after") {
        out.push_str("  after = Actor.state(__sc_actor) or stop \"state\"\n");
    }
    let uses_reply = ident_referenced(cond, "reply");
    out.push_str("  case __sc_step_last\n");
    if uses_reply {
        let _ = writeln!(out, "    Ok(reply): assert ({cond})");
    } else {
        let _ = writeln!(out, "    Ok(_): assert ({cond})");
    }
    out.push_str("    Error(_): assert false\n");
    out.push_str("  end\n");
}

pub fn render_statechart_test(
    actor_source: &str,
    report: &StatechartReport,
    dest_path: Option<&Path>,
) -> String {
    let mut out = rewrite_module_header(actor_source, dest_path);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push('\n');
    let mut epoch_ts = String::new();
    format_time(&mut epoch_ts, RECOVERY_EPOCH);

    if let Some(ref v) = report.violation {
        let _ = writeln!(
            out,
            "test \"statechart counterexample for {}\"",
            report.actor_name
        );
        let _ = writeln!(
            out,
            "  __sc_actor = Actor.start_at({}, Time.parse(\"{epoch_ts}\") or stop \"time\")",
            report.actor_name
        );
        if v.trace.is_empty() {
            if let Some(ref cond) = v.condition_text {
                if ident_referenced(cond, "before") {
                    out.push_str("  before = Actor.state(__sc_actor) or stop \"state\"\n");
                }
                if ident_referenced(cond, "after") {
                    out.push_str("  after = Actor.state(__sc_actor) or stop \"state\"\n");
                }
                if ident_referenced(cond, "now") {
                    let _ = writeln!(out, "  now = Time.parse(\"{epoch_ts}\") or stop \"time\"");
                }
                let _ = writeln!(out, "  assert ({cond})");
            } else {
                out.push_str("  assert false\n");
            }
        }
        let len = v.trace.len();
        for (idx, step) in v.trace.iter().enumerate() {
            if idx + 1 < len {
                if step.is_timer {
                    let _ = writeln!(
                        out,
                        "  Actor.advance(__sc_actor, {})",
                        format_mo_duration(step.duration_us)
                    );
                } else {
                    let call = format_send_call(&report.actor_name, step, &[]);
                    let _ = writeln!(out, "  _step_{idx} = {call}");
                }
            } else {
                emit_violation_last_step(&mut out, &report.actor_name, step, v);
            }
        }
        out.push_str("end\n");
    } else {
        let _ = writeln!(out, "test \"statechart path for {}\"", report.actor_name);
        let _ = writeln!(
            out,
            "  __sc_actor = Actor.start_at({}, Time.parse(\"{epoch_ts}\") or stop \"time\")",
            report.actor_name
        );
        for step in &report.representative_trace {
            if step.is_timer {
                let _ = writeln!(
                    out,
                    "  Actor.advance(__sc_actor, {})",
                    format_mo_duration(step.duration_us)
                );
            } else {
                let call = format_send_call(&report.actor_name, step, &[]);
                let _ = writeln!(out, "  assert {call} is Ok(_)");
            }
        }
        out.push_str("  assert Actor.state(__sc_actor) is Ok(_)\n");
        out.push_str("end\n");
    }
    out
}
