//! `.motrace` flight recording replay (`mo replay FILE.motrace [--fix] [--to-test]`).

use std::io::Write;
use std::path::Path;

use mo_base::{DiagBag, DisplayMetrics, SourceMap, render_diagnostic_default};
use mo_base::{RenderFormat, TerminalEncoding};
use mo_bytecode::{Capability, FunctionKind, TypeKind, load as load_bytecode};
use mo_check::{LibraryMode, LoadOptions, check_program, load_program_bytes};
use mo_check::{default_embedded_library, default_library_root};
use mo_codegen::compile_services;
use mo_core::check_program_services;
use mo_def::limits::{MO_CLI_CHECK_SIZE, MO_LIMIT_TRACE_BYTES};
use mo_host::HostContext;
use mo_host::trace::{
    RecordedHttpRequest, TraceFile, TraceKind, TraceOutcome, TracePlayer, decode_trace,
};
use mo_lower::lower_services;
use mo_service::binary::push_json_string;
use mo_vm::{Image, Limits, Outcome, Process};

#[cfg(unix)]
fn os_path(bytes: &[u8]) -> std::path::PathBuf {
    use std::os::unix::ffi::OsStrExt;
    std::path::PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
fn os_path(bytes: &[u8]) -> std::path::PathBuf {
    std::path::PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

const UNICODE_METRICS: DisplayMetrics = DisplayMetrics {
    next_grapheme: mo_prim::unicode16::next_grapheme_bytes,
    display_width: mo_prim::unicode16::display_width_bytes,
};

pub struct TraceReplayOptions<'a> {
    pub trace_path: &'a Path,
    pub revised_file: Option<&'a [u8]>,
    pub to_test: bool,
    pub output_file: Option<&'a Path>,
    pub json: bool,
    pub library: Option<&'a Path>,
    pub version: &'a str,
}

fn lib_mode_for(library: Option<&Path>) -> LibraryMode {
    match library {
        Some(dir) => LibraryMode::Directory(dir.to_path_buf()),
        None => LibraryMode::Embedded {
            library: default_embedded_library(),
            entry_root: default_library_root(),
        },
    }
}

fn render_diags(sources: &SourceMap, diags: &mut DiagBag, errors: &mut dyn Write) {
    diags.sort();
    for d in diags.items() {
        if let Ok(buf) = render_diagnostic_default(
            sources,
            d,
            RenderFormat::Text,
            TerminalEncoding::Utf8,
            UNICODE_METRICS,
        ) {
            let _ = errors.write_all(&buf);
        }
    }
    let _ = errors.flush();
}

pub(crate) fn compile_entry(
    entry_path: &[u8],
    library: Option<&Path>,
    errors: &mut dyn Write,
) -> Result<(Image, Vec<u8>), String> {
    compile_trace_source(entry_path, &[], library, false, errors)
}

pub(crate) fn compile_trace_source(
    entry_path: &[u8],
    source_bundle: &[u8],
    library: Option<&Path>,
    test: bool,
    errors: &mut dyn Write,
) -> Result<(Image, Vec<u8>), String> {
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let opts = LoadOptions {
        library: lib_mode_for(library),
        upgrade: false,
        syntax_arena_limit: MO_CLI_CHECK_SIZE as usize,
    };
    let compiled = (|| -> Option<Vec<u8>> {
        let set = if source_bundle.is_empty() {
            load_program_bytes(&mut sources, entry_path, &opts, &mut diags)?
        } else {
            let bundle = mo_service::binary::bundle::read_bundle(source_bundle)?;
            let entry = bundle.files.iter().find(|file| file.path == bundle.entry)?;
            sources
                .add_bytes(entry.path.as_bytes(), entry.content.as_slice())
                .ok()?;
            for file in bundle.files.iter().filter(|file| file.path != bundle.entry) {
                sources
                    .add_bytes(file.path.as_bytes(), file.content.as_slice())
                    .ok()?;
            }
            mo_check::load_bundle_with_library(&mut sources, &opts, &mut diags)?
        };
        if diags.has_any() {
            return None;
        }
        let prog = check_program(Some(&sources), set, &mut diags)?;
        if diags.has_any() {
            return None;
        }
        let lowered = if test {
            mo_lower::lower_test_services(&prog, Some(&sources), &mut diags)?
        } else {
            lower_services(&prog, Some(&sources), &mut diags)?
        };
        if diags.has_any() {
            return None;
        }
        let svcs = (!lowered.services.items.is_empty()).then_some(&lowered.services);
        if !check_program_services(&lowered.arena, &lowered.program, svcs, &mut diags) {
            return None;
        }
        let wire = compile_services(&lowered.arena, &lowered.program, svcs, &mut diags)?;
        (!diags.has_any()).then_some(wire)
    })();
    let Some(wire) = compiled else {
        render_diags(&sources, &mut diags, errors);
        return Err("the program does not compile; mo check shows why".to_string());
    };
    let bc = load_bytecode(&wire)
        .map_err(|e| format!("compiled bytecode does not load: {}", e.reason))?;
    let image = Image::init(bc, Limits::default())
        .map_err(|boxed| format!("compiled program could not start: {}", boxed.1.reason))?;
    Ok((image, wire))
}

pub(crate) fn test_args(
    proc: &mut Process<'_>,
    image: &Image,
    trace: &TraceFile,
) -> Result<Vec<mo_heap::Value>, String> {
    let file = image.file();
    let function = file
        .functions
        .get(trace.entry_fn as usize)
        .ok_or_else(|| "recorded test function is missing".to_string())?;
    if function.parameters.len() != trace.initial_args.len() {
        return Err("recorded test arguments do not match the entry function".to_string());
    }
    function
        .parameters
        .iter()
        .zip(&trace.initial_args)
        .map(|(param, bytes)| {
            if bytes.is_empty() && file.types.get(param.ty).kind == TypeKind::Capability {
                return proc
                    .make_real_capability(param.ty)
                    .map_err(|_| "could not prepare replay capability".to_string());
            }
            mo_heap::saved::decode_value(proc.heap(), &file.types, param.ty, bytes)
                .map_err(|e| format!("invalid recorded test input: {e:?}"))
        })
        .collect()
}

pub(crate) fn find_main_entry(image: &Image) -> Option<u32> {
    let file = image.file();
    if file.modules.is_empty() {
        return None;
    }
    let mod0 = file.string(file.modules[0].name);
    let want = format!("{mod0}.main.entry");
    file.functions.iter().enumerate().find_map(|(i, f)| {
        (f.module == 0 && f.kind == FunctionKind::Function && file.string(f.name) == want)
            .then_some(i as u32)
    })
}

pub(crate) fn find_wire_entry(image: &Image) -> Option<u32> {
    let file = image.file();
    if file.modules.is_empty() {
        return None;
    }
    let mod0 = file.string(file.modules[0].name);
    let want = format!("{mod0}.%api.wire");
    file.functions
        .iter()
        .enumerate()
        .find_map(|(i, f)| (file.string(f.name) == want).then_some(i as u32))
}

#[derive(Debug)]
pub(crate) enum TraceOutcomeClass {
    Returned(String),
    FailedLike(String),
    StoppedLike(String),
    HttpStatus(i64),
}

pub(crate) fn recorded_class(trace: &TraceFile) -> TraceOutcomeClass {
    match &trace.outcome {
        TraceOutcome::Returned(r) => TraceOutcomeClass::Returned(r.clone()),
        TraceOutcome::Failed { reason, .. } => TraceOutcomeClass::FailedLike(reason.clone()),
        TraceOutcome::Stopped { reason, .. } => TraceOutcomeClass::StoppedLike(reason.clone()),
        TraceOutcome::HttpResponse { status, .. } => {
            TraceOutcomeClass::HttpStatus(i64::from(*status))
        }
    }
}

pub(crate) fn class_matches(recorded: &TraceOutcomeClass, replayed: &TraceOutcomeClass) -> bool {
    match (recorded, replayed) {
        (TraceOutcomeClass::Returned(a), TraceOutcomeClass::Returned(b)) => a == b,
        (TraceOutcomeClass::FailedLike(a), TraceOutcomeClass::FailedLike(b)) => a == b,
        (TraceOutcomeClass::StoppedLike(a), TraceOutcomeClass::StoppedLike(b)) => a == b,
        (TraceOutcomeClass::HttpStatus(a), TraceOutcomeClass::HttpStatus(b)) => a == b,
        _ => false,
    }
}

pub(crate) fn class_failed_side(class: &TraceOutcomeClass) -> bool {
    match class {
        TraceOutcomeClass::FailedLike(_) | TraceOutcomeClass::StoppedLike(_) => true,
        TraceOutcomeClass::HttpStatus(s) => *s >= 500,
        TraceOutcomeClass::Returned(_) => false,
    }
}

fn render_value(image: &Image, ty: u32, val: &mo_heap::Value) -> String {
    mo_heap::print::value_print_bounded(&image.file().types, ty, val, true, 4096)
        .unwrap_or_else(|| "<unprintable>".to_string())
}

pub(crate) struct ReplayRun {
    pub(crate) class: TraceOutcomeClass,
    pub(crate) events_consumed: usize,
}

fn replay_test(image: &Image, player: TracePlayer, trace: &TraceFile) -> Result<ReplayRun, String> {
    let mut host = HostContext::stdio(Vec::new(), Vec::new());
    host.set_trace_player(player.clone());
    let mut proc = Process::new(image, Limits::default(), host);
    let args = test_args(&mut proc, image, trace)?;
    let function = &image.file().functions[trace.entry_fn as usize];
    let class = match proc.call(trace.entry_fn, args) {
        Outcome::Returned(value)
            if function.kind == FunctionKind::Promise && value.as_int() > 0 =>
        {
            TraceOutcomeClass::FailedLike(format!("promise condition {}", value.as_int()))
        }
        Outcome::Returned(value) => {
            TraceOutcomeClass::Returned(render_value(image, function.result_type, &value))
        }
        Outcome::Failed(defect) => TraceOutcomeClass::FailedLike(defect.reason),
        Outcome::Stopped(defect) => TraceOutcomeClass::StoppedLike(defect.reason),
    };
    Ok(ReplayRun {
        class,
        events_consumed: player.events_consumed(),
    })
}

pub(crate) fn replay_main(image: &Image, player: TracePlayer) -> Result<ReplayRun, String> {
    let Some(main_fn) = find_main_entry(image) else {
        return Err("the entry module has no main function".to_string());
    };
    let mut host = HostContext::stdio(Vec::new(), Vec::new());
    host.set_trace_player(player.clone());
    let mut proc = Process::new(image, Limits::default(), host);
    let outcome = proc.call_main(main_fn);
    let result_ty = image.file().functions[main_fn as usize].result_type;
    let class = match &outcome {
        Outcome::Returned(val) => TraceOutcomeClass::Returned(render_value(image, result_ty, val)),
        Outcome::Failed(d) => TraceOutcomeClass::FailedLike(d.reason.clone()),
        Outcome::Stopped(d) => TraceOutcomeClass::StoppedLike(d.reason.clone()),
    };
    Ok(ReplayRun {
        class,
        events_consumed: player.events_consumed(),
    })
}

/// Builds the wire-function arguments for a recorded api request: method, target,
/// headers, body, and replay capabilities for the remaining parameters.
pub(crate) fn build_api_args(
    proc: &mut Process,
    image: &Image,
    wire_fn: u32,
    req: &RecordedHttpRequest,
) -> Result<Vec<mo_heap::Value>, String> {
    let file = image.file();
    let fn_def = &file.functions[wire_fn as usize];
    let pcount = fn_def.parameters.len();

    let mut args = Vec::with_capacity(pcount);
    let heap = proc.heap();
    let m_val = heap
        .alloc_text(req.method.clone())
        .map_err(|_| "out of memory".to_string())?;
    args.push(m_val);
    let t_val = heap
        .alloc_text(req.target.clone())
        .map_err(|_| "out of memory".to_string())?;
    args.push(t_val);

    let list_ty = fn_def.parameters[2].ty;
    let pair_ty = file.types.get(list_ty).parameters[0];
    let Some(pair_layout) = file.types.find_tuple_layout(pair_ty) else {
        return Err("compiled api bytecode is malformed".to_string());
    };
    let mut hdr_items = std::collections::VecDeque::with_capacity(req.headers.len());
    for (k, v) in &req.headers {
        let kv = heap
            .alloc_text(k.clone())
            .map_err(|_| "out of memory".to_string())?;
        let vv = heap
            .alloc_text(v.clone())
            .map_err(|_| "out of memory".to_string())?;
        let pair = heap
            .construct(&file.types, pair_layout, vec![kv, vv])
            .map_err(|_| "out of memory".to_string())?;
        hdr_items.push_back(pair);
    }
    let hdr_list = heap
        .alloc_list(hdr_items)
        .map_err(|_| "out of memory".to_string())?;
    args.push(hdr_list);
    let body_val = heap
        .alloc_bytes(req.body.clone())
        .map_err(|_| "out of memory".to_string())?;
    args.push(body_val);

    for p in fn_def.parameters.iter().skip(4) {
        let cap_val = proc
            .make_real_capability(p.ty)
            .map_err(|_| "could not prepare replay capability".to_string())?;
        args.push(cap_val);
    }
    Ok(args)
}

pub(crate) fn replay_api(
    image: &Image,
    player: TracePlayer,
    req: &RecordedHttpRequest,
) -> Result<ReplayRun, String> {
    let Some(wire_fn) = find_wire_entry(image) else {
        return Err("the entry module declares no api block".to_string());
    };
    let mut host = HostContext::stdio(Vec::new(), Vec::new());
    host.set_trace_player(player.clone());
    let mut proc = Process::new(image, Limits::default(), host);
    let args = build_api_args(&mut proc, image, wire_fn, req)?;
    let outcome = proc.call(wire_fn, args);
    let class = match &outcome {
        Outcome::Returned(val) => {
            let status = proc.heap().extract_field(val, 0).as_int();
            TraceOutcomeClass::HttpStatus(status)
        }
        Outcome::Failed(d) => TraceOutcomeClass::FailedLike(d.reason.clone()),
        Outcome::Stopped(d) => TraceOutcomeClass::StoppedLike(d.reason.clone()),
    };
    Ok(ReplayRun {
        class,
        events_consumed: player.events_consumed(),
    })
}

fn escape_mo_text(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '#' => out.push_str("\\#"),
            c if mo_def::is_invisible_scalar(c as u32) => {
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn mo_text_literal(text: &str) -> String {
    let mut s = String::new();
    escape_mo_text(&mut s, text);
    s
}

fn unwrap_case_rendering<'a>(rendered: &'a str, case: &str) -> Option<&'a str> {
    let prefix = format!("{case}(");
    if rendered.starts_with(&prefix) && rendered.ends_with(')') {
        Some(&rendered[prefix.len()..rendered.len() - 1])
    } else {
        None
    }
}

fn env_map_literals(mut rendered: &str) -> Option<Vec<(&str, &str)>> {
    fn literal(text: &str) -> Option<(&str, &str)> {
        let body = text.strip_prefix('"')?;
        let mut escape = false;
        for (index, ch) in body.char_indices() {
            if ch == '"' && !escape {
                return Some(text.split_at(index + 2));
            }
            escape = !escape && ch == '\\';
        }
        None
    }

    rendered = rendered.strip_prefix('{')?.strip_suffix('}')?.trim();
    let mut pairs = Vec::new();
    while !rendered.is_empty() {
        let (key, after_key) = literal(rendered)?;
        let (value, after_value) = literal(after_key.trim_start().strip_prefix(':')?.trim_start())?;
        pairs.push((key, value));
        let tail = after_value.trim_start();
        rendered = if tail.is_empty() {
            tail
        } else {
            tail.strip_prefix(',')?.trim_start()
        };
    }
    Some(pairs)
}

struct CapScript {
    env_entries: Vec<(String, String)>,
    clock_iso: Option<String>,
    console_input: Vec<String>,
    files_read: Vec<(String, String)>,
}

fn analyze_events(trace: &TraceFile) -> CapScript {
    use mo_host::trace::TraceBoundaryEvent;
    let mut script = CapScript {
        env_entries: Vec::new(),
        clock_iso: None,
        console_input: Vec::new(),
        files_read: Vec::new(),
    };
    let mut written_paths: Vec<String> = Vec::new();
    let mut read_paths: Vec<String> = Vec::new();
    for event in &trace.events {
        let TraceBoundaryEvent::HostOp {
            op,
            args_display,
            result_display,
            ..
        } = event
        else {
            continue;
        };
        let Some(host_op) = mo_def::HostOpId::from_u32(*op) else {
            continue;
        };
        let info = host_op.info();
        match (info.module, info.name) {
            ("Env", "get") => {
                if args_display.len() >= 2
                    && let Some(val_lit) = unwrap_case_rendering(result_display, "Some")
                    && !script
                        .env_entries
                        .iter()
                        .any(|(k, _)| k == &args_display[1])
                {
                    script
                        .env_entries
                        .push((args_display[1].clone(), val_lit.to_owned()));
                }
            }
            ("Env", "to_map") => {
                for (key, value) in env_map_literals(result_display).unwrap_or_default() {
                    if !script
                        .env_entries
                        .iter()
                        .any(|(existing, _)| existing == key)
                    {
                        let value = if mo_host::trace::is_sensitive_env_name(key.trim_matches('"'))
                        {
                            "\"<REDACTED>\""
                        } else {
                            value
                        };
                        script.env_entries.push((key.to_owned(), value.to_owned()));
                    }
                }
            }
            ("Clock", "now") => {
                if script.clock_iso.is_none() && !result_display.is_empty() {
                    script.clock_iso = Some(result_display.clone());
                }
            }
            ("Console", "read_line") => {
                if let Some(line_lit) = unwrap_case_rendering(result_display, "Some") {
                    script.console_input.push(line_lit.to_string());
                }
            }
            ("Files", "read_text") | ("ReadFiles", "read_text") => {
                if args_display.len() >= 2 {
                    let path_lit = &args_display[1];
                    if !written_paths.contains(path_lit)
                        && !read_paths.contains(path_lit)
                        && let Some(content) = unwrap_case_rendering(result_display, "Ok")
                    {
                        read_paths.push(path_lit.clone());
                        script
                            .files_read
                            .push((path_lit.clone(), content.to_string()));
                    }
                }
            }
            ("Files", "write_text") | ("Files", "append_text") | ("Files", "remove")
                if args_display.len() >= 2 && !written_paths.contains(&args_display[1]) =>
            {
                written_paths.push(args_display[1].clone());
            }
            _ => {}
        }
    }
    script
}

fn cap_expr(kind: Capability, trace: &TraceFile, script: &CapScript) -> Option<String> {
    match kind {
        Capability::Args => {
            let items: Vec<String> = trace.args.iter().map(|a| mo_text_literal(a)).collect();
            Some(format!("Args.of([{}])", items.join(", ")))
        }
        Capability::Env => {
            let entries: Vec<String> = script
                .env_entries
                .iter()
                .map(|(k, v)| format!("{k}: {v}"))
                .collect();
            Some(format!("Env.of({{{}}})", entries.join(", ")))
        }
        Capability::Console => {
            let items = script.console_input.join(", ");
            Some(format!("Console.fake_input([{items}])"))
        }
        Capability::Files => {
            let entries: Vec<String> = script
                .files_read
                .iter()
                .map(|(p, c)| format!("{p}: {c}"))
                .collect();
            Some(format!("Files.in_memory({{{}}})", entries.join(", ")))
        }
        Capability::ReadFiles => {
            let entries: Vec<String> = script
                .files_read
                .iter()
                .map(|(p, c)| format!("{p}: {c}"))
                .collect();
            Some(format!(
                "Files.in_memory({{{}}}).read_only",
                entries.join(", ")
            ))
        }
        Capability::Clock => {
            let iso = script
                .clock_iso
                .clone()
                .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string());
            let lit = mo_text_literal(&iso);
            Some(format!(
                "Clock.fixed(Time.parse({lit}) or stop \"recorded time\")"
            ))
        }
        Capability::Random => Some("Random.seeded(0)".to_string()),
        Capability::SecureRandom => Some("SecureRandom.seeded(0)".to_string()),
        Capability::Network => Some("Network.fake({})".to_string()),
        Capability::Sqlite => Some("Sqlite.fake()".to_string()),
        Capability::Command => Some("Command.fake({})".to_string()),
        Capability::Display => Some("Display.fake([])".to_string()),
        _ => None,
    }
}

fn main_cap_kinds(image: &Image, main_fn: u32) -> Result<Vec<Capability>, String> {
    let file = image.file();
    let mut kinds = Vec::new();
    for p in &file.functions[main_fn as usize].parameters {
        let ty = file.types.get(p.ty);
        if ty.kind != TypeKind::Capability {
            return Err("main takes a non-capability parameter".to_string());
        }
        let Some(cap) = ty.capability else {
            return Err("main takes an unknown capability".to_string());
        };
        kinds.push(cap);
    }
    Ok(kinds)
}

fn generate_main_test(trace: &TraceFile, image: &Image, main_fn: u32) -> Result<String, String> {
    let kinds = main_cap_kinds(image, main_fn)?;
    let script = analyze_events(trace);
    let mut exprs = Vec::with_capacity(kinds.len());
    for kind in &kinds {
        let Some(expr) = cap_expr(*kind, trace, &script) else {
            return Err(format!(
                "cannot synthesize a fake for capability {}",
                kind.name()
            ));
        };
        exprs.push(expr);
    }
    let call = format!("main({})", exprs.join(", "));
    let stem = Path::new(&trace.entry_source)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "trace".to_string());
    let test_name = format!("replay {stem}");
    let mut out = String::new();
    out.push_str(&format!("test \"{test_name}\"\n"));
    match &trace.outcome {
        TraceOutcome::Returned(rendered) => {
            out.push_str(&format!("  assert {call} == {rendered}\n"));
        }
        _ => {
            out.push_str(&format!("  result = {call}\n"));
            out.push_str("  assert result == 0\n");
        }
    }
    out.push_str("end\n");
    Ok(out)
}

fn wire_cap_kinds(image: &Image, wire_fn: u32) -> Result<Vec<Capability>, String> {
    let file = image.file();
    let mut kinds = Vec::new();
    for p in file.functions[wire_fn as usize].parameters.iter().skip(4) {
        let ty = file.types.get(p.ty);
        if ty.kind != TypeKind::Capability {
            return Err("api wire takes a non-capability parameter".to_string());
        }
        let Some(cap) = ty.capability else {
            return Err("api wire takes an unknown capability".to_string());
        };
        kinds.push(cap);
    }
    Ok(kinds)
}

fn generate_api_test(
    trace: &TraceFile,
    image: &Image,
    wire_fn: u32,
    req: &RecordedHttpRequest,
) -> Result<String, String> {
    let kinds = wire_cap_kinds(image, wire_fn)?;
    let script = analyze_events(trace);
    let mut exprs = Vec::with_capacity(kinds.len());
    for kind in &kinds {
        let Some(expr) = cap_expr(*kind, trace, &script) else {
            return Err(format!(
                "cannot synthesize a fake for capability {}",
                kind.name()
            ));
        };
        exprs.push(expr);
    }
    let mut req_expr = format!(
        "Api.request({}, {})",
        mo_text_literal(&req.method),
        mo_text_literal(&req.target)
    );
    for (k, v) in &req.headers {
        if k.eq_ignore_ascii_case("host") || k.eq_ignore_ascii_case("content-length") {
            continue;
        }
        req_expr = format!(
            "{req_expr}.with_header({}, {})",
            mo_text_literal(k),
            mo_text_literal(v)
        );
    }
    if !req.body.is_empty()
        && let Ok(text) = std::str::from_utf8(&req.body)
    {
        req_expr = format!("{req_expr}.with_text({})", mo_text_literal(text));
    }
    let stem = Path::new(&trace.entry_source)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "trace".to_string());
    let test_name = format!("replay api {stem}");
    let mod0 = image.file().string(image.file().modules[0].name);
    let caps_joined = if exprs.is_empty() {
        String::new()
    } else {
        format!(", {}", exprs.join(", "))
    };
    let mut out = String::new();
    out.push_str(&format!("test \"{test_name}\"\n"));
    out.push_str(&format!(
        "  response = ApiTest.send({mod0}, {req_expr}{caps_joined})\n"
    ));
    match &trace.outcome {
        TraceOutcome::HttpResponse { status, .. } => {
            out.push_str(&format!("  assert response.status == {status}\n"));
        }
        _ => {
            out.push_str("  assert response.status < 500\n");
        }
    }
    out.push_str("end\n");
    Ok(out)
}

fn generate_recorded_test(trace: &TraceFile, image: &Image) -> Result<String, String> {
    let file = image.file();
    let function = file
        .functions
        .get(trace.entry_fn as usize)
        .ok_or_else(|| "recorded test function is missing".to_string())?;
    let debug = &file.debug[trace.entry_fn as usize];
    let name = file.string(function.name);
    let header = format!("test {}\n", mo_text_literal(&format!("replay {name}")));
    if function.kind == FunctionKind::Test {
        let source = read_source_text(trace, None)
            .ok_or_else(|| "recorded test source is unavailable".to_string())?;
        let body = source
            .get(debug.start as usize..debug.end as usize)
            .and_then(|text| text.split_once('\n').map(|(_, body)| body))
            .ok_or_else(|| "recorded test body is unavailable".to_string())?;
        return Ok(format!("{header}{body}\n"));
    }

    let mut host = HostContext::stdio(Vec::new(), Vec::new());
    host.set_trace_player(TracePlayer::new(trace.events.clone()));
    let mut process = Process::new(image, Limits::default(), host);
    let arguments = test_args(&mut process, image, trace)?;
    let is_promise = function.kind == FunctionKind::Promise;
    let subject = if is_promise {
        debug.subject
    } else {
        trace.entry_fn
    };
    let subject_function = file
        .functions
        .get(subject as usize)
        .ok_or_else(|| "recorded promise subject is missing".to_string())?;
    let subject_name = file.string(subject_function.name);
    let module = file.string(file.modules[subject_function.module as usize].name);
    let subject_name = subject_name
        .strip_prefix(module)
        .and_then(|name| name.strip_prefix('.'))
        .unwrap_or(subject_name);
    let subject_name = subject_name.split('@').next().unwrap_or(subject_name);
    let script = analyze_events(trace);
    let mut out = header;
    let mut rendered = Vec::new();
    for (idx, (param, value)) in subject_function
        .parameters
        .iter()
        .zip(&arguments)
        .enumerate()
    {
        let ty = file.types.get(param.ty);
        let expr = if let Some(cap) = ty.capability {
            cap_expr(cap, trace, &script)
        } else {
            mo_heap::print::value_print_bounded(&file.types, param.ty, value, true, 4096)
        }
        .ok_or_else(|| "cannot render recorded test input as Mo source".to_string())?;
        if is_promise {
            let binding = debug
                .names
                .iter()
                .find(|name| name.reg as usize == idx && name.code_start == 0)
                .map(|name| file.string(name.name));
            if let Some(binding) = binding {
                out.push_str(&format!("  {binding} = {expr}\n"));
                rendered.push(binding.to_string());
                continue;
            }
        }
        rendered.push(expr);
    }
    let call = format!("{subject_name}({})", rendered.join(", "));
    if is_promise {
        out.push_str(&format!("  result = {call}\n"));
        for line in &debug.lines {
            out.push_str(&format!("  assert {}\n", file.string(line.text)));
        }
    } else {
        out.push_str(&format!("  _ = {call}\n"));
    }
    out.push_str("end\n");
    Ok(out)
}

fn embedded_entry_text(trace: &TraceFile) -> Option<String> {
    let bundle = mo_service::binary::bundle::read_bundle(&trace.source_bundle)?;
    let entry = bundle
        .files
        .into_iter()
        .find(|file| file.path == bundle.entry)?;
    String::from_utf8(entry.content).ok()
}

fn read_source_text(trace: &TraceFile, revised: Option<&[u8]>) -> Option<String> {
    if revised.is_none() && trace.kind == TraceKind::TestFailure {
        return embedded_entry_text(trace);
    }
    let path_bytes: Vec<u8> = match revised {
        Some(r) => r.to_vec(),
        None => trace.entry_source.as_bytes().to_vec(),
    };
    std::fs::read(os_path(&path_bytes))
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .or_else(|| {
            revised
                .is_none()
                .then(|| embedded_entry_text(trace))
                .flatten()
        })
}

#[must_use]
pub fn run_trace_replay(
    opts: &TraceReplayOptions<'_>,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    let bytes =
        match crate::rehearse::read_bounded_regular_file(opts.trace_path, MO_LIMIT_TRACE_BYTES) {
            Some(b) => b,
            None => {
                let _ = writeln!(
                    errors,
                    "mo replay: could not read {}",
                    opts.trace_path.display()
                );
                return 1;
            }
        };
    let trace = match decode_trace(&bytes) {
        Ok(t) => t,
        Err(msg) => {
            let _ = writeln!(errors, "mo replay: {}: {msg}", opts.trace_path.display());
            return 1;
        }
    };

    let entry_bytes: Vec<u8> = match opts.revised_file {
        Some(r) => r.to_vec(),
        None => trace.entry_source.as_bytes().to_vec(),
    };
    let fixing = opts.revised_file.is_some();

    if opts.to_test {
        let Some(trace) = mo_host::trace::redact_trace_for_export(trace) else {
            let _ = writeln!(
                errors,
                "mo replay: trace cannot be safely redacted for export"
            );
            return 1;
        };
        return run_to_test(opts, &trace, &entry_bytes, output, errors);
    }

    let source =
        if fixing || (trace.kind != TraceKind::TestFailure && os_path(&entry_bytes).is_file()) {
            &[][..]
        } else {
            &trace.source_bundle
        };
    let (image, _wire) = match compile_trace_source(
        &entry_bytes,
        source,
        opts.library,
        trace.kind == TraceKind::TestFailure,
        errors,
    ) {
        Ok(pair) => pair,
        Err(msg) => {
            let _ = writeln!(errors, "mo replay: {msg}");
            return 1;
        }
    };

    let player = TracePlayer::new(trace.events.clone());
    let run = match trace.kind {
        TraceKind::TestFailure => replay_test(&image, player, &trace),
        TraceKind::Main => replay_main(&image, player),
        TraceKind::ApiRequest => {
            let Some(req) = trace.http_request.clone() else {
                let _ = writeln!(errors, "mo replay: api trace holds no request");
                return 1;
            };
            replay_api(&image, player, &req)
        }
        other => {
            let _ = writeln!(
                errors,
                "mo replay: trace kind {other:?} is not supported yet"
            );
            return 1;
        }
    };
    let run = match run {
        Ok(r) => r,
        Err(msg) => {
            let _ = writeln!(errors, "mo replay: {msg}");
            return 1;
        }
    };

    let recorded = recorded_class(&trace);
    let verdict = if !fixing {
        if class_matches(&recorded, &run.class) {
            "reproduced"
        } else {
            "diverged"
        }
    } else if class_failed_side(&recorded) {
        if class_failed_side(&run.class) {
            "still_fails"
        } else {
            "fixed"
        }
    } else if class_matches(&recorded, &run.class) {
        "reproduced"
    } else {
        "diverged"
    };

    let kind_name = match trace.kind {
        TraceKind::Main => "main",
        TraceKind::ApiRequest => "api-request",
        TraceKind::DisplaySession => "display-session",
        TraceKind::TestFailure => "test-failure",
    };

    if opts.json {
        let mut line = String::from("{\"record\":\"version\",\"format\":\"1.0\",\"mo\":");
        push_json_string(&mut line, opts.version);
        line.push_str("}\n");
        let _ = output.write_all(line.as_bytes());
        let mut s = String::from("{\"record\":\"trace-replay\",\"kind\":");
        push_json_string(&mut s, kind_name);
        s.push_str(",\"verdict\":");
        push_json_string(&mut s, verdict);
        s.push_str(&format!(
            ",\"events_consumed\":{},\"events_total\":{},\"total_steps\":{}",
            run.events_consumed,
            trace.events.len(),
            trace.total_steps
        ));
        s.push_str("}\n");
        let _ = output.write_all(s.as_bytes());
    } else {
        let _ = writeln!(output, "kind: {kind_name}");
        let _ = writeln!(
            output,
            "events: {} consumed of {}",
            run.events_consumed,
            trace.events.len()
        );
        match &run.class {
            TraceOutcomeClass::Returned(v) => {
                let _ = writeln!(output, "replayed: returned {v}");
            }
            TraceOutcomeClass::FailedLike(r) => {
                let _ = writeln!(output, "replayed: failed: {r}");
            }
            TraceOutcomeClass::StoppedLike(r) => {
                let _ = writeln!(output, "replayed: stopped: {r}");
            }
            TraceOutcomeClass::HttpStatus(s) => {
                let _ = writeln!(output, "replayed: http status {s}");
            }
        }
        let _ = writeln!(output, "verdict: {verdict}");
    }

    match verdict {
        "reproduced" | "fixed" => 0,
        _ => 1,
    }
}

fn run_to_test(
    opts: &TraceReplayOptions<'_>,
    export: &mo_host::trace::RedactedTrace,
    entry_bytes: &[u8],
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    let trace = &export.trace;
    let source = if opts.revised_file.is_none()
        && (trace.kind == TraceKind::TestFailure || !os_path(entry_bytes).is_file())
    {
        &trace.source_bundle[..]
    } else {
        &[]
    };
    let (image, _wire) = match compile_trace_source(
        entry_bytes,
        source,
        opts.library,
        trace.kind == TraceKind::TestFailure,
        errors,
    ) {
        Ok(pair) => pair,
        Err(msg) => {
            let _ = writeln!(errors, "mo replay: {msg}");
            return 1;
        }
    };
    let block = match trace.kind {
        TraceKind::TestFailure => generate_recorded_test(trace, &image),
        TraceKind::Main => {
            let Some(main_fn) = find_main_entry(&image) else {
                let _ = writeln!(errors, "mo replay: the entry module has no main function");
                return 1;
            };
            generate_main_test(trace, &image, main_fn)
        }
        TraceKind::ApiRequest => {
            let Some(wire_fn) = find_wire_entry(&image) else {
                let _ = writeln!(errors, "mo replay: the entry module declares no api block");
                return 1;
            };
            let Some(req) = trace.http_request.clone() else {
                let _ = writeln!(errors, "mo replay: api trace holds no request");
                return 1;
            };
            generate_api_test(trace, &image, wire_fn, &req)
        }
        other => {
            let _ = writeln!(
                errors,
                "mo replay: trace kind {other:?} is not supported yet"
            );
            return 1;
        }
    };
    let block = match block {
        Ok(b) => b,
        Err(msg) => {
            let _ = writeln!(errors, "mo replay: {msg}");
            return 1;
        }
    };

    if !export.permits_text(&block) {
        let _ = writeln!(errors, "mo replay: cannot safely export generated test");
        return 1;
    }
    match opts.output_file {
        Some(dest) => {
            let mut content = match read_source_text(trace, opts.revised_file) {
                Some(src) => {
                    let mut s = src;
                    if !s.ends_with('\n') {
                        s.push('\n');
                    }
                    s.push('\n');
                    s
                }
                None => String::new(),
            };
            content.push_str(&block);
            if !export.permits_text(&content) {
                let _ = writeln!(
                    errors,
                    "mo replay: cannot safely export source with generated test"
                );
                return 1;
            }
            if let Err(err) = std::fs::write(dest, content) {
                let _ = writeln!(
                    errors,
                    "mo replay: could not write {}: {err}",
                    dest.display()
                );
                return 1;
            }
            if !opts.json {
                let _ = writeln!(output, "test written to {}", dest.display());
            } else {
                let mut s = String::from("{\"record\":\"trace-to-test\",\"file\":");
                push_json_string(&mut s, &dest.display().to_string());
                s.push_str("}\n");
                let _ = output.write_all(s.as_bytes());
            }
            0
        }
        None => {
            let _ = output.write_all(block.as_bytes());
            0
        }
    }
}
