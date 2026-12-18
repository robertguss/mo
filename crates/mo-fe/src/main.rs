#![forbid(unsafe_code)]

use std::env;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use mo_base::{
    DiagBag, Diagnostic, DisplayMetrics, NO_FILE, RenderFormat, SourceError, SourceMap, Span,
    TerminalEncoding, render_diagnostic_default, render_totals_json, render_version_json,
};
use mo_bytecode::{
    BigIntSign, ConstantValue, TypeKind, disassemble as disassemble_bytecode,
    load as load_bytecode, write as write_bytecode,
};
use mo_check::{CheckStage, CheckedProgram, LibraryMode, LoadOptions, run_stage};
use mo_codegen::{
    compile as compile_core, compile_verified_services as compile_core_verified_services,
};
use mo_core::{
    CoreDocument, CoreTextKind, check_program, detect_kind, parse_document, parse_program,
    parse_run, print_document, print_program, verify_program_services,
};
use mo_def::limits::{MO_LIMIT_CORE_TEXT_SIZE, MO_LIMIT_FILE_SIZE};
use mo_def::{ErrorCode, MO_VERSION};
use mo_heap::print::value_print;
use mo_host::HostContext;
use mo_lower::{lower_services, lower_test_services};
use mo_prim::unicode16::{display_width_bytes, next_grapheme_bytes};
use mo_syntax::{parse_fragment, parse_module, read_header};
use mo_vm::{Engine, Image, Limits, Outcome, Process};

const UNICODE16_METRICS: DisplayMetrics = DisplayMetrics {
    next_grapheme: next_grapheme_bytes,
    display_width: display_width_bytes,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckKind {
    Auto,
    Program,
    Run,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrintKind {
    Auto,
    Exact(CoreTextKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParseMode {
    Module,
    Fragment,
    Header,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmitMode {
    None,
    Core,
    Bytecode,
}

fn print_usage(mut w: impl Write) -> io::Result<()> {
    writeln!(w, "usage:")?;
    writeln!(
        w,
        "  mo-fe core-check [--json] [--kind auto|program|run] [FILE.core|-]"
    )?;
    writeln!(
        w,
        "  mo-fe core-print [--json] [--kind auto|<kind>] [FILE.core|-]"
    )?;
    writeln!(
        w,
        "  mo-fe core-check-batch [--kind run|program|auto] FILE..."
    )?;
    writeln!(
        w,
        "  mo-fe core-print-batch [--kind run|program|auto|<kind>] FILE..."
    )?;
    writeln!(
        w,
        "  mo-fe codegen-core-batch [--kind run|program|auto] [--out-dir DIR] [--] FILE..."
    )?;
    writeln!(w, "  mo-fe parse-batch [--fragment|--header] [--] FILE...")?;
    writeln!(
        w,
        "  mo-fe check [--stage=load|modules|signatures|full] [--emit=core|bytecode] [--emit-tests] [--library DIR|--lib DIR|--no-library] [--json] FILE.mo"
    )?;
    writeln!(
        w,
        "  mo-fe lower [--tests] [--library DIR|--lib DIR|--no-library] [--json] FILE.mo"
    )?;
    writeln!(
        w,
        "  mo-fe lower-batch [--tests] [--library DIR|--lib DIR|--no-library] [--] FILE..."
    )?;
    writeln!(w, "  mo-fe [--engine vm|jit] --core FILE.core")?;
    writeln!(w, "  mo-fe [--engine vm|jit] --core-test FILE.core TEST")
}

fn parse_check_kind(raw: &str) -> Result<CheckKind, String> {
    match raw {
        "auto" => Ok(CheckKind::Auto),
        "program" => Ok(CheckKind::Program),
        "run" => Ok(CheckKind::Run),
        other => Err(format!(
            "invalid --kind {other:?}: expected auto, program, or run"
        )),
    }
}

fn parse_print_kind(raw: &str) -> Result<PrintKind, String> {
    if raw == "auto" {
        return Ok(PrintKind::Auto);
    }
    CoreTextKind::from_cli_name(raw)
        .map(PrintKind::Exact)
        .ok_or_else(|| format!("invalid --kind {raw:?}"))
}

fn read_bounded(mut reader: impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let max_read = limit.saturating_add(1);
    reader.by_ref().take(max_read).read_to_end(&mut buf)?;
    Ok(buf)
}

fn read_core_input(path: Option<&str>) -> io::Result<(String, Vec<u8>)> {
    match path {
        None | Some("-") => {
            let bytes = read_bounded(io::stdin().lock(), MO_LIMIT_CORE_TEXT_SIZE)?;
            Ok(("<stdin>".to_string(), bytes))
        }
        Some(p) => {
            let file = File::open(Path::new(p))?;
            let bytes = read_bounded(file, MO_LIMIT_CORE_TEXT_SIZE)?;
            Ok((p.to_string(), bytes))
        }
    }
}

fn render_diags(
    diags: &DiagBag,
    sources: &SourceMap,
    patch_file: Option<(u32, usize)>,
    format: RenderFormat,
    mut err: impl Write,
) -> io::Result<()> {
    for orig in diags.items() {
        let mut diag = orig.clone();
        if let Some((file_id, byte_len)) = patch_file
            && diag.primary.span.file == NO_FILE
            && (diag.primary.span.end as usize) <= byte_len
        {
            diag.primary.span.file = file_id;
        }
        match render_diagnostic_default(
            sources,
            &diag,
            format,
            TerminalEncoding::Utf8,
            UNICODE16_METRICS,
        ) {
            Ok(rendered) => err.write_all(&rendered)?,
            Err(_) => {
                writeln!(
                    err,
                    "error E{:04}: {}",
                    diag.code.number(),
                    diag.message.as_str_lossy()
                )?;
            }
        }
    }
    Ok(())
}

fn resolve_check_kind(kind: CheckKind, bytes: &[u8]) -> CoreTextKind {
    match kind {
        CheckKind::Program => CoreTextKind::Program,
        CheckKind::Run => CoreTextKind::Run,
        CheckKind::Auto => match detect_kind(bytes) {
            Some(CoreTextKind::Run) => CoreTextKind::Run,
            _ => CoreTextKind::Program,
        },
    }
}

fn resolve_print_kind(kind: PrintKind, bytes: &[u8]) -> CoreTextKind {
    match kind {
        PrintKind::Exact(k) => k,
        PrintKind::Auto => detect_kind(bytes).unwrap_or(CoreTextKind::Program),
    }
}

fn run_core_check(args: &[String], mut err: impl Write) -> u8 {
    let mut format = RenderFormat::Text;
    let mut kind = CheckKind::Auto;
    let mut path: Option<&str> = None;
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--json" {
            format = RenderFormat::Json;
        } else if arg == "--kind" {
            i += 1;
            let Some(val) = args.get(i) else {
                let _ = writeln!(err, "error: --kind requires an argument");
                return 2;
            };
            match parse_check_kind(val) {
                Ok(k) => kind = k,
                Err(msg) => {
                    let _ = writeln!(err, "error: {msg}");
                    return 2;
                }
            }
        } else if let Some(val) = arg.strip_prefix("--kind=") {
            match parse_check_kind(val) {
                Ok(k) => kind = k,
                Err(msg) => {
                    let _ = writeln!(err, "error: {msg}");
                    return 2;
                }
            }
        } else if arg == "--help" || arg == "-h" {
            let _ = print_usage(&mut err);
            return 0;
        } else if arg != "-" && arg.starts_with('-') {
            let _ = writeln!(err, "error: unknown flag {arg:?}");
            return 2;
        } else if path.is_some() {
            let _ = writeln!(err, "error: unexpected extra argument {arg:?}");
            return 2;
        } else {
            path = Some(arg);
        }
        i += 1;
    }

    let (label, bytes) = match read_core_input(path) {
        Ok(res) => res,
        Err(e) => {
            let _ = writeln!(err, "error: cannot read {}: {e}", path.unwrap_or("<stdin>"));
            return 2;
        }
    };

    let target_kind = resolve_check_kind(kind, &bytes);
    let mut diags = DiagBag::new();
    let parsed_prog = match target_kind {
        CoreTextKind::Run => parse_run(&bytes, &mut diags).map(|r| (r.arena, r.value.program)),
        _ => parse_program(&bytes, &mut diags).map(|p| (p.arena, p.value)),
    };

    let Some((arena, program)) = parsed_prog else {
        let mut sources = SourceMap::new();
        let patch = sources
            .add_bytes(label.into_bytes(), bytes.clone())
            .ok()
            .map(|id| (id, bytes.len()));
        if render_diags(&diags, &sources, patch, format, &mut err).is_err() {
            return 2;
        }
        return 1;
    };

    let mut check_diags = DiagBag::new();
    if check_program(&arena, &program, &mut check_diags) {
        0
    } else {
        let empty = SourceMap::new();
        if render_diags(&check_diags, &empty, None, format, &mut err).is_err() {
            return 2;
        }
        1
    }
}

fn run_core_print(args: &[String], mut out: impl Write, mut err: impl Write) -> u8 {
    let mut format = RenderFormat::Text;
    let mut kind = PrintKind::Auto;
    let mut path: Option<&str> = None;
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--json" {
            format = RenderFormat::Json;
        } else if arg == "--kind" {
            i += 1;
            let Some(val) = args.get(i) else {
                let _ = writeln!(err, "error: --kind requires an argument");
                return 2;
            };
            match parse_print_kind(val) {
                Ok(k) => kind = k,
                Err(msg) => {
                    let _ = writeln!(err, "error: {msg}");
                    return 2;
                }
            }
        } else if let Some(val) = arg.strip_prefix("--kind=") {
            match parse_print_kind(val) {
                Ok(k) => kind = k,
                Err(msg) => {
                    let _ = writeln!(err, "error: {msg}");
                    return 2;
                }
            }
        } else if arg == "--help" || arg == "-h" {
            let _ = print_usage(&mut err);
            return 0;
        } else if arg != "-" && arg.starts_with('-') {
            let _ = writeln!(err, "error: unknown flag {arg:?}");
            return 2;
        } else if path.is_some() {
            let _ = writeln!(err, "error: unexpected extra argument {arg:?}");
            return 2;
        } else {
            path = Some(arg);
        }
        i += 1;
    }

    let (label, bytes) = match read_core_input(path) {
        Ok(res) => res,
        Err(e) => {
            let _ = writeln!(err, "error: cannot read {}: {e}", path.unwrap_or("<stdin>"));
            return 2;
        }
    };

    let target_kind = resolve_print_kind(kind, &bytes);
    let mut diags = DiagBag::new();
    let Some(parsed) = parse_document(target_kind, &bytes, &mut diags) else {
        let mut sources = SourceMap::new();
        let patch = sources
            .add_bytes(label.into_bytes(), bytes.clone())
            .ok()
            .map(|id| (id, bytes.len()));
        if render_diags(&diags, &sources, patch, format, &mut err).is_err() {
            return 2;
        }
        return 1;
    };

    match print_document(&parsed.arena, &parsed.value) {
        Ok(text) => {
            if out.write_all(text.as_bytes()).is_err() {
                return 2;
            }
            0
        }
        Err(e) => {
            let _ = writeln!(err, "error: cannot print Core document: {e}");
            1
        }
    }
}

fn run_core_check_batch(args: &[String], mut out: impl Write, mut err: impl Write) -> u8 {
    let mut kind = CheckKind::Run;
    let mut files: Vec<&str> = Vec::new();
    let mut i = 0usize;
    let mut literal_only = false;
    while i < args.len() {
        let arg = args[i].as_str();
        if !literal_only && arg == "--" {
            literal_only = true;
        } else if !literal_only && arg == "--kind" {
            i += 1;
            let Some(val) = args.get(i) else {
                let _ = writeln!(err, "error: --kind requires an argument");
                return 2;
            };
            match parse_check_kind(val) {
                Ok(k) => kind = k,
                Err(msg) => {
                    let _ = writeln!(err, "error: {msg}");
                    return 2;
                }
            }
        } else if !literal_only && let Some(val) = arg.strip_prefix("--kind=") {
            match parse_check_kind(val) {
                Ok(k) => kind = k,
                Err(msg) => {
                    let _ = writeln!(err, "error: {msg}");
                    return 2;
                }
            }
        } else if !literal_only && arg.starts_with('-') {
            let _ = writeln!(err, "error: unknown flag {arg:?}");
            return 2;
        } else {
            files.push(arg);
        }
        i += 1;
    }

    for path in files {
        let Ok(file) = File::open(Path::new(path)) else {
            let _ = writeln!(out, "8");
            return 8;
        };
        let Ok(bytes) = read_bounded(file, MO_LIMIT_CORE_TEXT_SIZE) else {
            let _ = writeln!(out, "8");
            return 8;
        };
        let target_kind = resolve_check_kind(kind, &bytes);
        let mut diags = DiagBag::new();
        let parsed = match target_kind {
            CoreTextKind::Run => parse_run(&bytes, &mut diags).map(|r| (r.arena, r.value.program)),
            _ => parse_program(&bytes, &mut diags).map(|p| (p.arena, p.value)),
        };
        let status: u8 = match parsed {
            None => 4,
            Some((arena, program)) => {
                if check_program(&arena, &program, &mut diags) {
                    0
                } else {
                    5
                }
            }
        };
        if let Some(first) = diags.items().first() {
            let detail = first.reason.as_ref().unwrap_or(&first.message);
            if writeln!(
                out,
                "{status} E{:04} {}",
                first.code.number(),
                detail.as_str_lossy()
            )
            .is_err()
            {
                return 8;
            }
        } else if writeln!(out, "{status}").is_err() {
            return 8;
        }
    }

    if out.flush().is_err() { 8 } else { 0 }
}

fn run_core_print_batch(args: &[String], mut out: impl Write, mut err: impl Write) -> u8 {
    let mut kind = PrintKind::Exact(CoreTextKind::Run);
    let mut files: Vec<&str> = Vec::new();
    let mut i = 0usize;
    let mut literal_only = false;
    while i < args.len() {
        let arg = args[i].as_str();
        if !literal_only && arg == "--" {
            literal_only = true;
        } else if !literal_only && arg == "--kind" {
            i += 1;
            let Some(val) = args.get(i) else {
                let _ = writeln!(err, "error: --kind requires an argument");
                return 2;
            };
            match parse_print_kind(val) {
                Ok(k) => kind = k,
                Err(msg) => {
                    let _ = writeln!(err, "error: {msg}");
                    return 2;
                }
            }
        } else if !literal_only && let Some(val) = arg.strip_prefix("--kind=") {
            match parse_print_kind(val) {
                Ok(k) => kind = k,
                Err(msg) => {
                    let _ = writeln!(err, "error: {msg}");
                    return 2;
                }
            }
        } else if !literal_only && arg.starts_with('-') {
            let _ = writeln!(err, "error: unknown flag {arg:?}");
            return 2;
        } else {
            files.push(arg);
        }
        i += 1;
    }

    for path in files {
        let Ok(file) = File::open(Path::new(path)) else {
            return 8;
        };
        let Ok(bytes) = read_bounded(file, MO_LIMIT_CORE_TEXT_SIZE) else {
            return 8;
        };
        let target_kind = resolve_print_kind(kind, &bytes);
        let mut diags = DiagBag::new();
        let printed = parse_document(target_kind, &bytes, &mut diags).and_then(|parsed| {
            let doc: CoreDocument = parsed.value;
            print_document(&parsed.arena, &doc).ok()
        });
        match printed {
            Some(text) => {
                if writeln!(out, "R {}", text.len()).is_err()
                    || out.write_all(text.as_bytes()).is_err()
                {
                    return 8;
                }
            }
            None => {
                let code = diags.items().first().map_or(0, |d| d.code.number());
                if writeln!(out, "E {code}").is_err() {
                    return 8;
                }
            }
        }
    }

    if out.flush().is_err() { 8 } else { 0 }
}

fn push_source_load_diag(diags: &mut DiagBag, path: &str, err: SourceError) {
    let (code, message, reason) = match err {
        SourceError::Unreadable(_) => (
            ErrorCode::ModuleMissing,
            "a module's file can't be read",
            Some("Every module is found from its name under the root folder (reference 2.1)."),
        ),
        SourceError::FileTooBig => (ErrorCode::FileTooBig, "a source file is too big", None),
        SourceError::ProgramTooBig => (
            ErrorCode::ProgramTooBig,
            "the program's source is too big",
            None,
        ),
        SourceError::TooManyFiles => (
            ErrorCode::TooManyFiles,
            "the program has too many source files",
            None,
        ),
        SourceError::PathTooLong => (
            ErrorCode::PathTooLong,
            "a source file's path is too long",
            None,
        ),
    };
    let mut diag = Diagnostic::new(code, Span::NONE, message).with_primary_text(path);
    if let Some(r) = reason {
        diag = diag.with_reason(r);
    }
    let _ = diags.push(diag);
}

fn load_parse_source(
    path: Option<&str>,
    sources: &mut SourceMap,
    diags: &mut DiagBag,
) -> Option<u32> {
    match path {
        None | Some("-") => match read_bounded(io::stdin().lock(), MO_LIMIT_FILE_SIZE) {
            Ok(bytes) => match sources.add_bytes(b"<stdin>".to_vec(), bytes) {
                Ok(id) => Some(id),
                Err(err) => {
                    push_source_load_diag(diags, "<stdin>", err);
                    None
                }
            },
            Err(e) => {
                push_source_load_diag(diags, "<stdin>", SourceError::Unreadable(e.to_string()));
                None
            }
        },
        Some(p) => match sources.add_file(Path::new(p)) {
            Ok(id) => Some(id),
            Err(err) => {
                push_source_load_diag(diags, p, err);
                None
            }
        },
    }
}

fn run_parse_batch(args: &[String], mut out: impl Write, mut err: impl Write) -> u8 {
    let mut mode = ParseMode::Module;
    let mut files: Vec<&str> = Vec::new();
    let mut literal_only = false;
    for arg in args {
        let a = arg.as_str();
        if !literal_only && a == "--" {
            literal_only = true;
        } else if !literal_only && a == "--fragment" {
            mode = ParseMode::Fragment;
        } else if !literal_only && a == "--header" {
            mode = ParseMode::Header;
        } else if !literal_only && a.starts_with('-') {
            let _ = writeln!(err, "error: unknown flag {a:?}");
            return 2;
        } else {
            files.push(a);
        }
    }

    for path in files {
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        let ok = if let Some(file) = load_parse_source(Some(path), &mut sources, &mut diags) {
            let parsed = match mode {
                ParseMode::Module => parse_module(&sources, file, &mut diags).is_some(),
                ParseMode::Fragment => parse_fragment(&sources, file, &mut diags).is_some(),
                ParseMode::Header => read_header(&sources, file, &mut diags).is_some(),
            };
            parsed && !diags.has_any()
        } else {
            false
        };
        if ok {
            if writeln!(out, "0").is_err() {
                return 8;
            }
        } else {
            let code = diags.items().first().map_or(0, |d| d.code.number());
            if writeln!(out, "1 {} E{:04}", diags.len(), code).is_err() {
                return 8;
            }
        }
    }
    if out.flush().is_err() { 8 } else { 0 }
}

fn compile_checked_program(
    checked: &CheckedProgram,
    sources: &SourceMap,
    tests_mode: bool,
    emit: EmitMode,
    diags: &mut DiagBag,
) -> Option<Option<String>> {
    let lowered = if tests_mode {
        lower_test_services(checked, Some(sources), diags)
    } else {
        lower_services(checked, Some(sources), diags)
    }?;
    if diags.has_any() {
        return None;
    }
    let verified = verify_program_services(
        &lowered.arena,
        &lowered.program,
        Some(&lowered.services),
        diags,
    )?;
    if diags.has_any() {
        return None;
    }

    if emit == EmitMode::None {
        return Some(None);
    }

    let wire = if emit == EmitMode::Bytecode {
        let bytes = compile_core_verified_services(verified, diags)?;
        if diags.has_any() {
            return None;
        }
        Some(bytes)
    } else {
        None
    };

    let printed = match emit {
        EmitMode::None => None,
        EmitMode::Core => match print_program(&lowered.arena, &lowered.program) {
            Ok(text) => Some(text),
            Err(_) => {
                let _ = diags.push(Diagnostic::new(
                    ErrorCode::ToolPipeline,
                    Span::NONE,
                    "Core text exceeds its output budget",
                ));
                return None;
            }
        },
        EmitMode::Bytecode => {
            let bytes = wire.as_deref()?;
            match disassemble_bytecode(bytes) {
                Ok(text) => Some(text),
                Err(err) => {
                    let _ = diags.push(
                        Diagnostic::new(
                            ErrorCode::ToolPipeline,
                            Span::NONE,
                            "bytecode text could not be emitted",
                        )
                        .with_primary_text(err.reason),
                    );
                    return None;
                }
            }
        }
    };

    Some(printed)
}

fn emit_check_diagnostics(
    command: &str,
    sources: &SourceMap,
    diags: &mut DiagBag,
    format: RenderFormat,
    mut out: impl Write,
    mut err: impl Write,
) -> u8 {
    diags.sort();
    if format == RenderFormat::Json {
        if out
            .write_all(&render_version_json(command, MO_VERSION))
            .is_err()
        {
            let _ = writeln!(err, "mo: could not write version record");
            return 1;
        }
        let mut written = 0u64;
        let mut dropped = diags.dropped();
        let mut ok = true;
        for diag in diags.items() {
            match render_diagnostic_default(
                sources,
                diag,
                RenderFormat::Json,
                TerminalEncoding::Utf8,
                UNICODE16_METRICS,
            ) {
                Ok(rendered) => {
                    if out.write_all(&rendered).is_ok() {
                        written += 1;
                    } else {
                        ok = false;
                        break;
                    }
                }
                Err(_) => {
                    dropped += 1;
                }
            }
        }
        let status = i32::from(diags.has_any() || dropped != 0 || !ok);
        if ok {
            ok = out
                .write_all(&render_totals_json(written, u64::from(dropped), status))
                .is_ok()
                && out.flush().is_ok();
        }
        if !ok {
            let _ = writeln!(err, "mo: could not write diagnostics");
            return 1;
        }
        return status as u8;
    }

    let mut dropped = diags.dropped();
    let mut ok = true;
    for diag in diags.items() {
        match render_diagnostic_default(
            sources,
            diag,
            RenderFormat::Text,
            TerminalEncoding::Utf8,
            UNICODE16_METRICS,
        ) {
            Ok(rendered) => {
                if err.write_all(&rendered).is_err() {
                    ok = false;
                    break;
                }
            }
            Err(_) => {
                dropped += 1;
            }
        }
    }
    if ok && dropped != 0 {
        ok = writeln!(
            err,
            "{dropped} diagnostics omitted: diagnostic storage or output limit"
        )
        .is_ok();
    }
    if !ok || err.flush().is_err() {
        let _ = writeln!(err, "mo: could not write diagnostics");
        return 1;
    }
    u8::from(diags.has_any() || dropped != 0)
}

fn run_check_stage(args: &[String], mut out: impl Write, mut err: impl Write) -> u8 {
    let mut stage = CheckStage::Full;
    let mut library = LibraryMode::default_embedded();
    let mut format = RenderFormat::Text;
    let mut emit = EmitMode::None;
    let mut emit_tests = false;
    let mut path: Option<&str> = None;
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--json" {
            format = RenderFormat::Json;
        } else if arg == "--no-library" {
            library = LibraryMode::None;
        } else if arg == "--emit-tests" {
            emit_tests = true;
        } else if arg == "--emit" {
            i += 1;
            let Some(val) = args.get(i) else {
                let _ = writeln!(err, "error: --emit requires an argument");
                return 2;
            };
            match val.as_str() {
                "core" => emit = EmitMode::Core,
                "bytecode" => emit = EmitMode::Bytecode,
                other => {
                    let _ = writeln!(
                        err,
                        "error: unsupported --emit {other:?}: expected core or bytecode"
                    );
                    return 2;
                }
            }
        } else if let Some(val) = arg.strip_prefix("--emit=") {
            match val {
                "core" => emit = EmitMode::Core,
                "bytecode" => emit = EmitMode::Bytecode,
                other => {
                    let _ = writeln!(
                        err,
                        "error: unsupported --emit {other:?}: expected core or bytecode"
                    );
                    return 2;
                }
            }
        } else if arg == "--library" || arg == "--lib" {
            i += 1;
            let Some(val) = args.get(i) else {
                let _ = writeln!(err, "error: {arg} requires an argument");
                return 2;
            };
            library = LibraryMode::Directory(PathBuf::from(val));
        } else if let Some(val) = arg
            .strip_prefix("--library=")
            .or_else(|| arg.strip_prefix("--lib="))
        {
            library = LibraryMode::Directory(PathBuf::from(val));
        } else if arg == "--stage" {
            i += 1;
            let Some(val) = args.get(i) else {
                let _ = writeln!(err, "error: --stage requires an argument");
                return 2;
            };
            let Some(parsed) = CheckStage::parse(val) else {
                let _ = writeln!(
                    err,
                    "error: invalid --stage {val:?}: expected load, modules, signatures, or full"
                );
                return 2;
            };
            stage = parsed;
        } else if let Some(val) = arg.strip_prefix("--stage=") {
            let Some(parsed) = CheckStage::parse(val) else {
                let _ = writeln!(
                    err,
                    "error: invalid --stage {val:?}: expected load, modules, signatures, or full"
                );
                return 2;
            };
            stage = parsed;
        } else if arg == "--help" || arg == "-h" {
            let _ = print_usage(&mut err);
            return 0;
        } else if arg.starts_with('-') {
            let _ = writeln!(err, "error: unknown flag {arg:?}");
            return 2;
        } else if path.is_some() {
            let _ = writeln!(err, "error: unexpected extra argument {arg:?}");
            return 2;
        } else {
            path = Some(arg);
        }
        i += 1;
    }

    if format == RenderFormat::Json && emit != EmitMode::None {
        let _ = writeln!(
            err,
            "--json and --emit cannot be combined: \"--json\" \"--emit\""
        );
        return 2;
    }

    let Some(entry) = path else {
        let _ = writeln!(err, "error: check requires a FILE.mo argument");
        return 2;
    };

    let options = LoadOptions {
        library,
        ..LoadOptions::default()
    };
    let mut result = run_stage(entry, &options, stage);
    let mut emitted_text = None;
    if stage == CheckStage::Full
        && result.ok()
        && let Some(checked) = result.program.as_ref()
        && let Some(printed) = compile_checked_program(
            checked,
            &result.sources,
            emit_tests,
            emit,
            &mut result.diags,
        )
    {
        emitted_text = printed;
    }

    if let Some(text) = emitted_text
        && !result.diags.has_any()
        && format == RenderFormat::Text
        && (out.write_all(text.as_bytes()).is_err() || out.flush().is_err())
    {
        let _ = result.diags.push(Diagnostic::new(
            ErrorCode::ToolPipeline,
            Span::NONE,
            "compiled output could not be written",
        ));
    }

    emit_check_diagnostics(
        "check",
        &result.sources,
        &mut result.diags,
        format,
        out,
        err,
    )
}

fn run_lower(args: &[String], mut out: impl Write, mut err: impl Write) -> u8 {
    let mut tests_mode = false;
    let mut library = LibraryMode::default_embedded();
    let mut format = RenderFormat::Text;
    let mut path: Option<&str> = None;
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--tests" {
            tests_mode = true;
        } else if arg == "--json" {
            format = RenderFormat::Json;
        } else if arg == "--no-library" {
            library = LibraryMode::None;
        } else if arg == "--library" || arg == "--lib" {
            i += 1;
            let Some(val) = args.get(i) else {
                let _ = writeln!(err, "error: {arg} requires an argument");
                return 2;
            };
            library = LibraryMode::Directory(PathBuf::from(val));
        } else if let Some(val) = arg
            .strip_prefix("--library=")
            .or_else(|| arg.strip_prefix("--lib="))
        {
            library = LibraryMode::Directory(PathBuf::from(val));
        } else if arg == "--help" || arg == "-h" {
            let _ = print_usage(&mut err);
            return 0;
        } else if arg.starts_with('-') {
            let _ = writeln!(err, "error: unknown flag {arg:?}");
            return 2;
        } else if path.is_some() {
            let _ = writeln!(err, "error: unexpected extra argument {arg:?}");
            return 2;
        } else {
            path = Some(arg);
        }
        i += 1;
    }

    let Some(entry) = path else {
        let _ = writeln!(err, "error: lower requires a FILE.mo argument");
        return 2;
    };

    let options = LoadOptions {
        library,
        ..LoadOptions::default()
    };
    let mut result = run_stage(entry, &options, CheckStage::Full);
    let mut emitted = None;
    if result.ok()
        && let Some(checked) = result.program.as_ref()
        && let Some(printed) = compile_checked_program(
            checked,
            &result.sources,
            tests_mode,
            EmitMode::Core,
            &mut result.diags,
        )
    {
        emitted = printed;
    }

    if let Some(text) = emitted
        && !result.diags.has_any()
    {
        if out.write_all(text.as_bytes()).is_err() || out.flush().is_err() {
            let _ = writeln!(err, "mo: compiled output could not be written");
            return 1;
        }
        return 0;
    }

    emit_check_diagnostics(
        "lower",
        &result.sources,
        &mut result.diags,
        format,
        out,
        err,
    )
}

fn run_lower_batch(args: &[String], mut out: impl Write, mut err: impl Write) -> u8 {
    let mut tests_mode = false;
    let mut library = LibraryMode::default_embedded();
    let mut files: Vec<&str> = Vec::new();
    let mut literal_only = false;
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if !literal_only && arg == "--" {
            literal_only = true;
        } else if !literal_only && arg == "--tests" {
            tests_mode = true;
        } else if !literal_only && arg == "--no-library" {
            library = LibraryMode::None;
        } else if !literal_only && (arg == "--library" || arg == "--lib") {
            i += 1;
            let Some(val) = args.get(i) else {
                let _ = writeln!(err, "error: {arg} requires an argument");
                return 2;
            };
            library = LibraryMode::Directory(PathBuf::from(val));
        } else if !literal_only
            && let Some(val) = arg
                .strip_prefix("--library=")
                .or_else(|| arg.strip_prefix("--lib="))
        {
            library = LibraryMode::Directory(PathBuf::from(val));
        } else if !literal_only && arg.starts_with('-') {
            let _ = writeln!(err, "error: unknown flag {arg:?}");
            return 2;
        } else {
            files.push(arg);
        }
        i += 1;
    }

    let options = LoadOptions {
        library,
        ..LoadOptions::default()
    };
    for path in files {
        let mut result = run_stage(path, &options, CheckStage::Full);
        let emitted = if result.ok()
            && let Some(checked) = result.program.as_ref()
        {
            compile_checked_program(
                checked,
                &result.sources,
                tests_mode,
                EmitMode::Core,
                &mut result.diags,
            )
            .flatten()
        } else {
            None
        };
        match emitted {
            Some(text) if !result.diags.has_any() => {
                if writeln!(out, "R {}", text.len()).is_err()
                    || out.write_all(text.as_bytes()).is_err()
                {
                    return 8;
                }
            }
            _ => {
                result.diags.sort();
                let code = result.diags.items().first().map_or(0, |d| d.code.number());
                if writeln!(out, "E {code}").is_err() {
                    return 8;
                }
            }
        }
    }
    if out.flush().is_err() { 8 } else { 0 }
}

fn run_codegen_core_batch(args: &[String], mut out: impl Write, mut err: impl Write) -> u8 {
    let mut kind = CheckKind::Auto;
    let mut bigints = false;
    let mut out_dir: Option<PathBuf> = None;
    let mut files: Vec<&str> = Vec::new();
    let mut literal_only = false;
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if !literal_only && arg == "--" {
            literal_only = true;
        } else if !literal_only && arg == "--bigints" {
            bigints = true;
        } else if !literal_only && arg == "--out-dir" {
            i += 1;
            let Some(val) = args.get(i) else {
                let _ = writeln!(err, "error: --out-dir requires an argument");
                return 2;
            };
            out_dir = Some(PathBuf::from(val));
        } else if !literal_only && let Some(val) = arg.strip_prefix("--out-dir=") {
            out_dir = Some(PathBuf::from(val));
        } else if !literal_only && arg == "--kind" {
            i += 1;
            let Some(val) = args.get(i) else {
                let _ = writeln!(err, "error: --kind requires an argument");
                return 2;
            };
            match parse_check_kind(val) {
                Ok(k) => kind = k,
                Err(msg) => {
                    let _ = writeln!(err, "error: {msg}");
                    return 2;
                }
            }
        } else if !literal_only && let Some(val) = arg.strip_prefix("--kind=") {
            match parse_check_kind(val) {
                Ok(k) => kind = k,
                Err(msg) => {
                    let _ = writeln!(err, "error: {msg}");
                    return 2;
                }
            }
        } else if !literal_only && arg.starts_with('-') {
            let _ = writeln!(err, "error: unknown flag {arg:?}");
            return 2;
        } else {
            files.push(arg);
        }
        i += 1;
    }

    for (idx, path) in files.iter().enumerate() {
        let Ok(file) = File::open(Path::new(path)) else {
            let _ = writeln!(out, "8");
            return 8;
        };
        let Ok(bytes) = read_bounded(file, MO_LIMIT_CORE_TEXT_SIZE) else {
            let _ = writeln!(out, "8");
            return 8;
        };
        let target_kind = resolve_check_kind(kind, &bytes);
        let mut diags = DiagBag::new();
        let parsed = match target_kind {
            CoreTextKind::Run => parse_run(&bytes, &mut diags).map(|r| (r.arena, r.value.program)),
            _ => parse_program(&bytes, &mut diags).map(|p| (p.arena, p.value)),
        };
        let Some((arena, program)) = parsed else {
            let code = diags.items().first().map_or(0, |d| d.code.number());
            if writeln!(out, "4 E{code:04}").is_err() {
                return 8;
            }
            continue;
        };
        let mut cdiags1 = DiagBag::new();
        let Some(bc1) = compile_core(&arena, &program, &mut cdiags1) else {
            let first = cdiags1.items().first();
            let code = first.map_or(0, |d| d.code.number());
            let detail = first
                .and_then(|d| d.reason.as_ref().or(Some(&d.message)))
                .map_or_else(String::new, |t| t.as_str_lossy().into_owned());
            if writeln!(out, "5 E{code:04} {detail}").is_err() {
                return 8;
            }
            continue;
        };
        let mut cdiags2 = DiagBag::new();
        let Some(bc2) = compile_core(&arena, &program, &mut cdiags2) else {
            if writeln!(out, "6 nondeterministic-failure").is_err() {
                return 8;
            }
            continue;
        };
        if bc1 != bc2 {
            if writeln!(out, "6 nondeterministic-bytes").is_err() {
                return 8;
            }
            continue;
        }
        let Ok(decoded) = load_bytecode(&bc1) else {
            if writeln!(out, "6 verify-failed").is_err() {
                return 8;
            }
            continue;
        };
        let Ok(rewritten) = write_bytecode(&decoded) else {
            if writeln!(out, "6 rewrite-failed").is_err() {
                return 8;
            }
            continue;
        };
        if bc1 != rewritten {
            if writeln!(out, "6 roundtrip-mismatch").is_err() {
                return 8;
            }
            continue;
        }
        if let Some(dir) = out_dir.as_ref() {
            let dest = dir.join(format!("{idx}.bc"));
            if fs::write(&dest, &bc1).is_err() {
                return 8;
            }
        }
        if bigints {
            let Some((sign, mag)) = decoded.constants.iter().find_map(|c| match &c.value {
                ConstantValue::BigInt { sign, magnitude } => Some((*sign, magnitude.as_slice())),
                _ => None,
            }) else {
                if writeln!(out, "6 missing-bigint-constant").is_err() {
                    return 8;
                }
                continue;
            };
            let sign_num = match sign {
                BigIntSign::Zero => 0u8,
                BigIntSign::Positive => 1u8,
                BigIntSign::Negative => 2u8,
            };
            let mut hex = String::with_capacity(mag.len().saturating_mul(2));
            for &b in mag {
                let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{b:02x}"));
            }
            if writeln!(out, "0 {sign_num}:{hex}").is_err() {
                return 8;
            }
        } else if writeln!(out, "0 {}", bc1.len()).is_err() {
            return 8;
        }
    }
    if out.flush().is_err() { 8 } else { 0 }
}

fn run_core_exec(
    args: &[String],
    with_test_name: bool,
    engine: Engine,
    mut out: impl Write,
    mut err: impl Write,
) -> u8 {
    let expected = if with_test_name { 2 } else { 1 };
    if args.len() != expected {
        let _ = writeln!(
            err,
            "error: expected {} argument(s)",
            if with_test_name {
                "FILE.core TEST"
            } else {
                "FILE.core"
            }
        );
        return 2;
    }
    let path = args[0].as_str();
    let test_name = if with_test_name {
        Some(args[1].as_str())
    } else {
        None
    };

    let (label, bytes) = match read_core_input(Some(path)) {
        Ok(res) => res,
        Err(e) => {
            let _ = writeln!(err, "error: cannot read {path}: {e}");
            return 2;
        }
    };
    let target_kind = resolve_check_kind(CheckKind::Auto, &bytes);
    let mut diags = DiagBag::new();
    let parsed = match target_kind {
        CoreTextKind::Run => parse_run(&bytes, &mut diags).map(|r| (r.arena, r.value.program)),
        _ => parse_program(&bytes, &mut diags).map(|p| (p.arena, p.value)),
    };
    let Some((arena, program)) = parsed else {
        let mut sources = SourceMap::new();
        let patch = sources
            .add_bytes(label.into_bytes(), bytes.clone())
            .ok()
            .map(|id| (id, bytes.len()));
        let _ = render_diags(&diags, &sources, patch, RenderFormat::Text, &mut err);
        return 1;
    };
    let mut chk_diags = DiagBag::new();
    if !check_program(&arena, &program, &mut chk_diags) {
        let empty = SourceMap::new();
        let _ = render_diags(&chk_diags, &empty, None, RenderFormat::Text, &mut err);
        return 1;
    }
    let mut cdiags = DiagBag::new();
    let Some(wire) = compile_core(&arena, &program, &mut cdiags) else {
        if cdiags
            .items()
            .iter()
            .any(|d| d.code == ErrorCode::CodegenUnsupported)
        {
            if writeln!(out, "unsupported").is_err() || out.flush().is_err() {
                return 2;
            }
            return 77;
        }
        let empty = SourceMap::new();
        let _ = render_diags(&cdiags, &empty, None, RenderFormat::Text, &mut err);
        return 1;
    };
    let file = match load_bytecode(&wire) {
        Ok(f) => f,
        Err(e) => {
            let _ = writeln!(err, "error: bytecode load failed: {e}");
            return 1;
        }
    };
    let target_name = test_name.unwrap_or(program.entry.as_str());
    let Some(fn_idx) = program.funs.iter().position(|f| f.name == target_name) else {
        let _ = writeln!(err, "error: entry function {target_name:?} not found");
        return 1;
    };
    if fn_idx >= file.functions.len() {
        let _ = writeln!(
            err,
            "error: entry function index {fn_idx} out of range ({})",
            file.functions.len()
        );
        return 1;
    }
    if !file.functions[fn_idx].parameters.is_empty() {
        let _ = writeln!(
            err,
            "error: entry function {target_name:?} expects {} parameters",
            file.functions[fn_idx].parameters.len()
        );
        return 1;
    }

    const CORE_EXEC_BUDGET: u64 = 250_000;
    let limits = Limits::default();
    let image = match Image::init_bounded_detailed(file, limits, CORE_EXEC_BUDGET) {
        Ok(img) => img,
        Err(boxed) => {
            let (_, is_failed, defect) = *boxed;
            let kind = if is_failed { "failed" } else { "stopped" };
            let detail = defect.detail.as_deref().unwrap_or(&defect.reason);
            if writeln!(out, "{kind}").is_err()
                || writeln!(out, "{detail}").is_err()
                || out.flush().is_err()
            {
                return 2;
            }
            return 0;
        }
    };
    let mut proc = Process::new(&image, limits, HostContext::stdio(Vec::new(), Vec::new()));
    if let Err(error) = proc.set_engine_eager(engine) {
        let _ = writeln!(err, "error: {error}");
        return 2;
    }
    let (outcome, _) = proc.call_with_budget(fn_idx as u32, Vec::new(), CORE_EXEC_BUDGET);
    let write_res = match outcome {
        Outcome::Returned(val) => {
            let res_ty = image.file().functions[fn_idx].result_type;
            let text = if image.file().types.get(res_ty).kind == TypeKind::Float {
                format!("0x{:016x}", val.as_float().to_bits())
            } else {
                value_print(&image.file().types, res_ty, &val)
            };
            writeln!(out, "returned").and_then(|()| writeln!(out, "{text}"))
        }
        Outcome::Failed(defect) => {
            let detail = defect.detail.as_deref().unwrap_or(&defect.reason);
            writeln!(out, "failed").and_then(|()| writeln!(out, "{detail}"))
        }
        Outcome::Stopped(defect) => {
            let detail = defect.detail.as_deref().unwrap_or(&defect.reason);
            writeln!(out, "stopped").and_then(|()| writeln!(out, "{detail}"))
        }
    };
    if write_res.is_err() || out.flush().is_err() {
        return 2;
    }
    0
}

fn dispatch(args: &[String], out: impl Write, mut err: impl Write) -> u8 {
    if args.first().is_some_and(|arg| arg == "--engine") {
        let [_, name, command, rest @ ..] = args else {
            let _ = writeln!(err, "error: expected --engine vm|jit --core FILE.core");
            return 2;
        };
        match (name.parse::<Engine>(), command.as_str()) {
            (Ok(engine), "--core" | "--core-test") => {
                return run_core_exec(rest, command == "--core-test", engine, out, err);
            }
            (Ok(_), _) => {
                let _ = writeln!(err, "error: --engine requires --core or --core-test");
            }
            (Err(error), _) => {
                let _ = writeln!(err, "error: {error}");
            }
        }
        return 2;
    }
    let Some(cmd) = args.first().map(String::as_str) else {
        let _ = print_usage(&mut err);
        return 2;
    };
    let rest = &args[1..];
    match cmd {
        "--core" => run_core_exec(rest, false, Engine::Vm, out, err),
        "--core-test" => run_core_exec(rest, true, Engine::Vm, out, err),
        "core-check" => run_core_check(rest, err),
        "core-print" => run_core_print(rest, out, err),
        "core-check-batch" => run_core_check_batch(rest, out, err),
        "core-print-batch" => run_core_print_batch(rest, out, err),
        "codegen-core-batch" => run_codegen_core_batch(rest, out, err),
        "parse-batch" => run_parse_batch(rest, out, err),
        "check" | "check-stage" => run_check_stage(rest, out, err),
        "lower" => run_lower(rest, out, err),
        "lower-batch" => run_lower_batch(rest, out, err),
        "--help" | "-h" | "help" => {
            let _ = print_usage(out);
            0
        }
        other => {
            let _ = writeln!(err, "error: unknown subcommand {other:?}");
            let _ = print_usage(&mut err);
            2
        }
    }
}

fn main() -> ExitCode {
    mo_host::confine::register_self_as_trampoline();
    let args: Vec<String> = env::args().skip(1).collect();
    let run = move || -> u8 {
        let stdout = io::stdout();
        let stderr = io::stderr();
        dispatch(
            &args,
            BufWriter::new(stdout.lock()),
            BufWriter::new(stderr.lock()),
        )
    };
    let code = match std::thread::Builder::new()
        .name("mo-fe-main".to_string())
        .stack_size(mo_def::limits::MO_SOURCE_STACK_SIZE as usize)
        .spawn(run)
    {
        Ok(handle) => handle.join().unwrap_or(1),
        Err(_) => 1,
    };
    ExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf()
    }

    #[test]
    fn cli_core_check_and_print_on_fixtures() {
        let greet = repo_root().join("tests/core/Greet.core");
        let greet_str = greet.to_str().unwrap().to_string();
        let raw = std::fs::read(&greet).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = dispatch(
            &["core-check".to_string(), greet_str.clone()],
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(out.is_empty());
        assert!(err.is_empty());

        let code = dispatch(
            &["core-print".to_string(), greet_str.clone()],
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert_eq!(out, raw);
        assert!(err.is_empty());

        out.clear();
        let code = dispatch(
            &["core-check-batch".to_string(), greet_str.clone()],
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        assert_eq!(out, b"0\n");

        out.clear();
        let code = dispatch(
            &["core-print-batch".to_string(), greet_str],
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        let expected_header = format!("R {}\n", raw.len());
        assert!(out.starts_with(expected_header.as_bytes()));
        assert_eq!(&out[expected_header.len()..], raw.as_slice());
    }

    #[test]
    fn cli_core_check_json_error_and_explicit_kind() {
        let bad_prog = repo_root().join("fuzz/corpus/fuzz_core_check/constant-fake.core");
        let bad_str = bad_prog.to_str().unwrap().to_string();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = dispatch(
            &[
                "core-check".to_string(),
                "--json".to_string(),
                "--kind=program".to_string(),
                bad_str.clone(),
            ],
            &mut out,
            &mut err,
        );
        assert_eq!(code, 1);
        let err_text = String::from_utf8(err).unwrap();
        assert!(err_text.contains("\"code\":\"E1021\""), "got: {err_text}");

        let mut batch_out = Vec::new();
        let mut batch_err = Vec::new();
        let code = dispatch(
            &["core-check-batch".to_string(), bad_str],
            &mut batch_out,
            &mut batch_err,
        );
        assert_eq!(code, 0);
        let line = String::from_utf8(batch_out).unwrap();
        assert!(line.starts_with("4 E1021 "), "got: {line}");
    }

    #[test]
    fn cli_check_stages_and_json_errors() {
        let greet = repo_root().join("examples/greet.mo");
        let greet_str = greet.to_str().unwrap().to_string();
        let mut out = Vec::new();
        let mut err = Vec::new();

        for stage in ["load", "modules", "signatures"] {
            out.clear();
            err.clear();
            let code = dispatch(
                &[
                    "check".to_string(),
                    format!("--stage={stage}"),
                    greet_str.clone(),
                ],
                &mut out,
                &mut err,
            );
            assert_eq!(
                code,
                0,
                "stage={stage}, stderr: {}",
                String::from_utf8_lossy(&err)
            );
            assert!(out.is_empty() && err.is_empty());
        }

        let e0084 = repo_root().join("tests/errors/e0084/main.mo");
        let e0084_str = e0084.to_str().unwrap().to_string();
        out.clear();
        err.clear();
        let code = dispatch(
            &[
                "check".to_string(),
                "--stage=signatures".to_string(),
                "--json".to_string(),
                e0084_str,
            ],
            &mut out,
            &mut err,
        );
        assert_eq!(code, 1);
        assert!(
            err.is_empty(),
            "unexpected stderr: {}",
            String::from_utf8_lossy(&err)
        );
        let json_out = String::from_utf8(out).unwrap();
        assert!(
            json_out.contains("\"record\":\"version\""),
            "got: {json_out}"
        );
        assert!(json_out.contains("\"code\":\"E0084\""), "got: {json_out}");
        assert!(
            json_out.contains("\"record\":\"totals\""),
            "got: {json_out}"
        );
    }

    #[test]
    fn cli_lower_and_emit_core_and_e1150() {
        let greet = repo_root().join("examples/greet.mo");
        let greet_str = greet.to_str().unwrap().to_string();
        let mut out = Vec::new();
        let mut err = Vec::new();

        let code = dispatch(
            &[
                "check".to_string(),
                "--emit=core".to_string(),
                greet_str.clone(),
            ],
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(err.is_empty());
        let emitted = String::from_utf8(out.clone()).unwrap();
        assert!(emitted.contains("(core 0.13 (Program "));
        assert!(emitted.contains("Greet.main"));

        out.clear();
        err.clear();
        let code = dispatch(
            &[
                "lower".to_string(),
                "--tests".to_string(),
                greet_str.clone(),
            ],
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        let test_core = String::from_utf8(out.clone()).unwrap();
        assert!(test_core.contains("Greet.greeting.example."));
        assert!(test_core.contains("Greet.test."));

        out.clear();
        err.clear();
        let code = dispatch(&["lower-batch".to_string(), greet_str], &mut out, &mut err);
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(out.starts_with(b"R "));

        let e1150 = repo_root().join("tests/errors/e1150/main.mo");
        let e1150_str = e1150.to_str().unwrap().to_string();
        out.clear();
        err.clear();
        let code = dispatch(&["check".to_string(), e1150_str], &mut out, &mut err);
        assert_eq!(code, 1);
        let err_text = String::from_utf8(err).unwrap();
        assert!(err_text.contains("E1150"), "got: {err_text}");
    }

    #[test]
    fn cli_emit_bytecode_disasm() {
        let greet = repo_root().join("examples/greet.mo");
        let greet_str = greet.to_str().unwrap().to_string();
        let mut out = Vec::new();
        let mut err = Vec::new();

        let code = dispatch(
            &[
                "check".to_string(),
                "--emit=bytecode".to_string(),
                greet_str,
            ],
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(err.is_empty());
        let dis = String::from_utf8(out).unwrap();
        assert!(dis.starts_with("bytecode 0.5 indexed\n"), "got: {dis}");
        assert!(dis.contains("Greet.main.entry"), "got: {dis}");
    }

    #[test]
    fn cli_core_exec_differential_protocol() {
        let core_path = repo_root().join("tests/differential/entry-returns-one.core");
        let core_str = core_path.to_str().unwrap().to_string();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = dispatch(&["--core".to_string(), core_str], &mut out, &mut err);
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert_eq!(String::from_utf8(out).unwrap(), "returned\n1\n");

        let tmp = std::env::temp_dir().join(format!("mo-fe-core-exec-{}.core", std::process::id()));
        std::fs::write(
            &tmp,
            "(core 0.13 (Program () ((FunDecl \"entry\" () (float) (lit (float 0x8000000000000000)) \"Generated\" (function) 0)) () \"entry\" (noSource)))\n",
        )
        .unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = dispatch(
            &["--core".to_string(), tmp.to_str().unwrap().to_string()],
            &mut out,
            &mut err,
        );
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "returned\n0x8000000000000000\n"
        );
    }
}
