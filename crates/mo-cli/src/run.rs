//! `mo run` execution for both compiled `.bc` files and lowered source programs
//! (`src/tools/run.c` parity).

use std::env;
use std::fs::File;
use std::io::{Read, Write};
use std::path::PathBuf;

use mo_base::{DiagBag, Diagnostic, SourceMap, Span};
use mo_bytecode::{BytecodeFile, Capability, FunctionKind, TypeKind, load as load_bytecode};
use mo_check::CheckedProgram;
use mo_core::{Metadata, Program as CoreProgram};
use mo_def::ErrorCode;
use mo_def::limits::{
    MO_CLI_ANCHOR_INSTRUCTIONS, MO_LIMIT_BYTECODE_SIZE, MO_LIMIT_DEFECT_TEXT_SIZE,
};
use mo_host::HostContext;
use mo_host::trace::{TraceKind, TraceOutcome as RecOutcome, TraceRecorder, encode_trace};
use mo_vm::{
    Defect, Image, Outcome, Process, find_actor_service_for_param, is_durable_actor_service,
    render_defect_raw,
};

use sha2::{Digest, Sha256};

use crate::anchors::{check_anchors, program_has_anchors};
use crate::cli::{Cli, Command};
use crate::fs_util::{bytes_to_path, io_error_message};
use crate::render::write_defect;

fn bytecode_error(diags: &mut DiagBag, code: ErrorCode, message: &str, detail: Option<&str>) {
    let mut diag = Diagnostic::new(code, Span::NONE, message);
    if let Some(d) = detail {
        diag = diag.with_primary_text(d);
    }
    if code.info().section.is_some() {
        diag = diag.with_reason("main declares the program's entry (reference 11.2).");
    }
    let _ = diags.push(diag);
}

/// Returns whether `path` is a `.bc` file by suffix or by `MOBC` 4-byte magic on a regular file
/// (`src/tools/run.c:mo_is_bytecode_path`). Never blocks on FIFOs or device nodes.
#[must_use]
pub fn is_bytecode_path(path: &[u8]) -> bool {
    if path.ends_with(b".bc") {
        return true;
    }
    #[cfg(unix)]
    let file = {
        let Ok(fd) = rustix::fs::open(
            bytes_to_path(path).as_ref(),
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::CLOEXEC
                | rustix::fs::OFlags::NOCTTY
                | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        ) else {
            return false;
        };
        File::from(fd)
    };
    #[cfg(not(unix))]
    let file = match File::open(bytes_to_path(path)) {
        Ok(f) => f,
        Err(_) => return false,
    };

    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let mut magic = [0u8; 4];
    let mut reader = file;
    reader.read_exact(&mut magic).is_ok() && &magic == b"MOBC"
}

/// Validates that `main_fn` satisfies `main`'s capability entry contract
/// (`src/tools/run.c:valid_bytecode_entry`).
#[must_use]
pub fn valid_bytecode_entry(file: &BytecodeFile, main_fn: u32) -> bool {
    let Some(func) = file.functions.get(main_fn as usize) else {
        return false;
    };
    if func.kind != FunctionKind::Function || file.types.get(func.result_type).kind != TypeKind::Int
    {
        return false;
    }
    let mut seen_caps = 0u32;
    let mut seen_actors: Vec<u32> = Vec::new();
    for (i, param) in func.parameters.iter().enumerate() {
        let ty = file.types.get(param.ty);
        if ty.kind != TypeKind::Capability {
            return false;
        }
        let Some(cap) = ty.capability else {
            return false;
        };
        let cap_num = cap as u32;
        if cap_num >= 31 {
            return false;
        }
        if cap == Capability::Simulation {
            let Some(svc_idx) = find_actor_service_for_param(file, main_fn, i as u32) else {
                return false;
            };
            if seen_actors.contains(&svc_idx) {
                return false;
            }
            seen_actors.push(svc_idx);
            continue;
        }
        let bit = 1u32 << cap_num;
        if (seen_caps & bit) != 0 {
            return false;
        }
        seen_caps |= bit;
    }
    true
}

fn main_starts_durable_actor(file: &BytecodeFile, main_fn: u32) -> bool {
    file.functions[main_fn as usize]
        .parameters
        .iter()
        .enumerate()
        .any(|(idx, _)| {
            find_actor_service_for_param(file, main_fn, idx as u32)
                .is_some_and(|service| is_durable_actor_service(file, service as usize))
        })
}

fn refuse_durable_main(diags: &mut DiagBag) -> i32 {
    bytecode_error(
        diags,
        ErrorCode::ToolServiceUnavailable,
        "mo run does not start durable actors; use mo serve",
        None,
    );
    1
}

#[cfg(unix)]
fn check_cli_folder(path: &[u8], flag_label: &str, diags: &mut DiagBag) -> Option<PathBuf> {
    use crate::fs_util::errno_message;
    let p = bytes_to_path(path);
    match rustix::fs::open(
        p.as_ref(),
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    ) {
        Ok(_fd) => Some(p.into_owned()),
        Err(err) => {
            let msg = format!("could not open {flag_label} folder");
            let detail = errno_message(err);
            bytecode_error(diags, ErrorCode::ToolPipeline, &msg, Some(&detail));
            None
        }
    }
}

#[cfg(not(unix))]
fn check_cli_folder(path: &[u8], flag_label: &str, diags: &mut DiagBag) -> Option<PathBuf> {
    let p = bytes_to_path(path);
    match std::fs::metadata(p.as_ref()) {
        Ok(m) if m.is_dir() => Some(p.into_owned()),
        Ok(_) => {
            let msg = format!("could not open {flag_label} folder");
            bytecode_error(
                diags,
                ErrorCode::ToolPipeline,
                &msg,
                Some("Not a directory"),
            );
            None
        }
        Err(err) => {
            let msg = format!("could not open {flag_label} folder");
            let detail = io_error_message(&err);
            bytecode_error(diags, ErrorCode::ToolPipeline, &msg, Some(&detail));
            None
        }
    }
}

fn open_cli_folders(cli: &Cli, diags: &mut DiagBag) -> Option<(Option<PathBuf>, Option<PathBuf>)> {
    let root_dir = match &cli.root {
        Some(r) => Some(check_cli_folder(r, "--root", diags)?),
        None => None,
    };
    let state_dir = match &cli.state_dir {
        Some(s) => Some(check_cli_folder(s, "--state-dir", diags)?),
        None => None,
    };
    Some((root_dir, state_dir))
}

fn stopped_simple(
    errors: &mut dyn Write,
    reason: &str,
    limit_name: Option<&'static str>,
    limit: usize,
) -> i32 {
    let defect = Defect {
        reason: reason.to_string(),
        limit_name,
        limit,
        detail: None,
        frames: Vec::new(),
        variables: Vec::new(),
        variables_unavailable: false,
    };
    if !write_defect(errors, None, &defect) {
        let _ = errors.write_all(b"mo: could not write the defect report\n");
        let _ = errors.flush();
    }
    70
}

fn trace_frames(
    file: &mo_bytecode::BytecodeFile,
    frames: &[mo_vm::DefectFrame],
) -> Vec<mo_host::trace::TraceFrame> {
    frames
        .iter()
        .map(|f| {
            let (file_name, start, end) = match f.span {
                Some((file_idx, start, end)) => (
                    String::from_utf8_lossy(&file.files[file_idx as usize]).into_owned(),
                    start,
                    end,
                ),
                None => (String::new(), 0, 0),
            };
            mo_host::trace::TraceFrame {
                function: file.function_name(f.function).to_string(),
                file: file_name,
                start,
                end,
            }
        })
        .collect()
}

fn write_trace_recording(dest: &[u8], entry_source: &str, bytes: &[u8], errors: &mut dyn Write) {
    let dest_path = bytes_to_path(dest);
    let target = if dest_path.is_dir() {
        let stem = PathBuf::from(entry_source)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "trace".to_string());
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        dest_path.join(format!("{stem}-{millis}.motrace"))
    } else {
        dest_path.into_owned()
    };
    if let Err(err) = mo_host::trace_file::write_recording(&target, bytes) {
        let _ = errors.write_all(
            format!(
                "mo: could not write the flight recording to {}: {}
",
                target.display(),
                io_error_message(&err)
            )
            .as_bytes(),
        );
        let _ = errors.flush();
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "run wiring threads compile options, host options, and recording options through one call"
)]
fn run_loaded_main(
    cli: &Cli,
    image: &Image,
    main_fn: u32,
    wire: &[u8],
    source_bundle: Vec<u8>,
    root_dir: Option<&PathBuf>,
    state_dir: Option<&PathBuf>,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    if output.flush().is_err() || errors.flush().is_err() {
        return stopped_simple(errors, "could not prepare console output", None, 0);
    }

    let file = image.file();
    let func = &file.functions[main_fn as usize];
    let mut needs_args = false;
    let mut needs_env = false;
    for param in &func.parameters {
        match file.types.get(param.ty).capability {
            Some(Capability::Args) => needs_args = true,
            Some(Capability::Env) => needs_env = true,
            _ => {}
        }
    }

    let mut args = Vec::new();
    if needs_args {
        args.reserve(cli.arguments.len());
        for raw in &cli.arguments {
            match std::str::from_utf8(raw) {
                Ok(s) => args.push(s.to_string()),
                Err(_) => {
                    return stopped_simple(
                        errors,
                        "arguments or environment are not valid UTF-8",
                        None,
                        0,
                    );
                }
            }
        }
    }

    let mut env_pairs = Vec::new();
    if needs_env {
        for (k, v) in env::vars_os() {
            match (k.into_string(), v.into_string()) {
                (Ok(ks), Ok(vs)) => env_pairs.push((ks, vs)),
                _ => {
                    return stopped_simple(
                        errors,
                        "arguments or environment are not valid UTF-8",
                        None,
                        0,
                    );
                }
            }
        }
    }

    let record_args = args.clone();
    #[cfg(unix)]
    let mut host = match HostContext::stdio_with_roots(
        args,
        env_pairs,
        root_dir.map(PathBuf::as_path),
        state_dir.map(PathBuf::as_path),
    ) {
        Ok(h) => h,
        Err(_) => {
            return stopped_simple(errors, "could not open the starting folder", None, 0);
        }
    };
    #[cfg(unix)]
    if let Some(path) = &cli.bundled_assets
        && let Err(reason) = host.set_bundled_assets(path)
    {
        return stopped_simple(errors, &reason, None, 0);
    }
    #[cfg(not(unix))]
    let host = {
        let _ = (root_dir, state_dir);
        HostContext::stdio(args, env_pairs)
    };

    let recorder = cli.record.as_ref().map(|_| {
        let mut sha = Sha256::new();
        sha.update(wire);
        let digest: [u8; 32] = sha.finalize().into();
        let entry_source = String::from_utf8_lossy(cli.file(0)).into_owned();
        TraceRecorder::new(
            TraceKind::Main,
            entry_source,
            digest,
            main_fn,
            record_args.clone(),
            Vec::new(),
            None,
        )
    });
    let mut host = host;
    host.enable_parallel_tasks();
    if let Some(rec) = &recorder {
        host.set_trace_recorder(rec.clone());
    }
    #[cfg(unix)]
    let _display_inspector = if let Some(sock_bytes) = &cli.inspect_socket {
        let sock_path = bytes_to_path(sock_bytes);
        match mo_host::DisplayInspectServer::start(sock_path.as_ref()) {
            Ok(srv) => {
                host.set_display_inspector(srv.registry());
                Some(srv)
            }
            Err(err) => {
                let _ = writeln!(errors, "mo: {err}");
                let _ = errors.flush();
                return 1;
            }
        }
    } else {
        None
    };
    let mut process = Process::new(image, cli.limits, host);
    let (outcome, steps) = process.call_main_counted(main_fn, Some(u64::MAX));
    let status = match &outcome {
        Outcome::Returned(val) => {
            let status = val.as_int();
            debug_assert!((0..=255).contains(&status));
            status as i32
        }
        Outcome::Failed(defect) | Outcome::Stopped(defect) => {
            if !write_defect(errors, Some(file), defect) {
                let _ = errors.write_all(b"mo: could not write the defect report\n");
                let _ = errors.flush();
            }
            70
        }
    };
    if let (Some(rec), Some(dest)) = (&recorder, cli.record.as_ref()) {
        let result_ty = file.functions[main_fn as usize].result_type;
        let trace_outcome = match &outcome {
            Outcome::Returned(val) => RecOutcome::Returned(
                mo_heap::print::value_print_bounded(&file.types, result_ty, val, true, 1024)
                    .unwrap_or_else(|| "<unprintable>".to_string()),
            ),
            Outcome::Failed(defect) => RecOutcome::Failed {
                reason: defect.reason.clone(),
                detail: defect.detail.clone(),
                frames: trace_frames(file, &defect.frames),
            },
            Outcome::Stopped(defect) => RecOutcome::Stopped {
                reason: defect.reason.clone(),
                detail: defect.detail.clone(),
                frames: trace_frames(file, &defect.frames),
            },
        };
        let mut trace = rec.finish(trace_outcome, steps);
        trace.source_bundle = source_bundle;
        match encode_trace(&trace) {
            Ok(bytes) => write_trace_recording(dest, &trace.entry_source, &bytes, errors),
            Err(msg) => {
                let _ = errors.write_all(
                    format!("mo: could not encode the flight recording: {msg}\n").as_bytes(),
                );
                let _ = errors.flush();
            }
        }
    }
    status
}

/// Loads and runs a precompiled `.bc` bytecode file (`src/tools/run.c:mo_run_bytecode`).
#[must_use]
pub fn run_bytecode(
    cli: &Cli,
    path: &[u8],
    output: &mut dyn Write,
    errors: &mut dyn Write,
    diags: &mut DiagBag,
) -> i32 {
    #[cfg(unix)]
    let file = {
        match rustix::fs::open(
            bytes_to_path(path).as_ref(),
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::CLOEXEC
                | rustix::fs::OFlags::NOCTTY
                | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(err) => {
                let detail = crate::fs_util::errno_message(err);
                bytecode_error(
                    diags,
                    ErrorCode::ToolPipeline,
                    "bytecode could not be loaded",
                    Some(&detail),
                );
                return 1;
            }
        }
    };
    #[cfg(not(unix))]
    let file = match File::open(bytes_to_path(path)) {
        Ok(f) => f,
        Err(err) => {
            let detail = io_error_message(&err);
            bytecode_error(
                diags,
                ErrorCode::ToolPipeline,
                "bytecode could not be loaded",
                Some(&detail),
            );
            return 1;
        }
    };

    let meta = match file.metadata() {
        Ok(m) if m.file_type().is_file() => m,
        Ok(_) => {
            bytecode_error(
                diags,
                ErrorCode::ToolPipeline,
                "bytecode could not be loaded",
                Some("not a regular file"),
            );
            return 1;
        }
        Err(err) => {
            let detail = io_error_message(&err);
            bytecode_error(
                diags,
                ErrorCode::ToolPipeline,
                "bytecode could not be loaded",
                Some(&detail),
            );
            return 1;
        }
    };
    if meta.len() > MO_LIMIT_BYTECODE_SIZE {
        bytecode_error(
            diags,
            ErrorCode::ToolPipeline,
            "bytecode could not be loaded",
            Some("bytecode exceeds MO_LIMIT_BYTECODE_SIZE"),
        );
        return 1;
    }

    let mut wire = Vec::with_capacity(meta.len() as usize);
    if let Err(err) = file.take(MO_LIMIT_BYTECODE_SIZE + 1).read_to_end(&mut wire) {
        let detail = io_error_message(&err);
        bytecode_error(
            diags,
            ErrorCode::ToolPipeline,
            "bytecode could not be loaded",
            Some(&detail),
        );
        return 1;
    }
    if (wire.len() as u64) > MO_LIMIT_BYTECODE_SIZE {
        bytecode_error(
            diags,
            ErrorCode::ToolPipeline,
            "bytecode could not be loaded",
            Some("bytecode exceeds MO_LIMIT_BYTECODE_SIZE"),
        );
        return 1;
    }

    run_bytecode_wire(cli, &wire, output, errors, diags)
}

pub(crate) fn run_bytecode_wire(
    cli: &Cli,
    wire: &[u8],
    output: &mut dyn Write,
    errors: &mut dyn Write,
    diags: &mut DiagBag,
) -> i32 {
    let bc_file = match load_bytecode(wire) {
        Ok(f) => f,
        Err(err) => {
            bytecode_error(
                diags,
                ErrorCode::ToolPipeline,
                "bytecode could not be loaded",
                Some(err.reason),
            );
            return 1;
        }
    };

    let main_fn = if bc_file.modules.is_empty() {
        None
    } else {
        let mod0 = bc_file.string(bc_file.modules[0].name);
        let want = format!("{mod0}.main.entry");
        bc_file.functions.iter().enumerate().find_map(|(i, f)| {
            (f.module == 0 && f.kind == FunctionKind::Function && bc_file.string(f.name) == want)
                .then_some(i as u32)
        })
    };

    let Some(main_fn) = main_fn else {
        if let Some(m0) = bc_file.modules.first() {
            let mod0 = bc_file.string(m0.name);
            let want_wire = format!("{mod0}.%api.wire");
            let has_api = bc_file.functions.iter().any(|f| {
                f.module == 0
                    && f.kind == FunctionKind::Function
                    && bc_file.string(f.name) == want_wire
            });
            if has_api {
                bytecode_error(
                    diags,
                    ErrorCode::ToolServiceUnavailable,
                    "mo run does not start api servers; use mo serve",
                    None,
                );
                return 1;
            }
            let has_durable = bc_file
                .services
                .iter()
                .enumerate()
                .any(|(idx, svc)| svc.module == 0 && is_durable_actor_service(&bc_file, idx));
            if has_durable {
                bytecode_error(
                    diags,
                    ErrorCode::ToolServiceUnavailable,
                    "mo run does not start durable actors; use mo serve",
                    None,
                );
                return 1;
            }
        }
        bytecode_error(
            diags,
            ErrorCode::MainContract,
            "the entry module has no main function",
            None,
        );
        return 1;
    };

    if main_starts_durable_actor(&bc_file, main_fn) {
        return refuse_durable_main(diags);
    }
    if !valid_bytecode_entry(&bc_file, main_fn) {
        bytecode_error(
            diags,
            ErrorCode::ToolPipeline,
            "bytecode could not be loaded",
            Some("entry function does not satisfy main's capability contract"),
        );
        return 1;
    }

    let Some((root_dir, state_dir)) = open_cli_folders(cli, diags) else {
        return 1;
    };

    let image = match Image::init(bc_file, cli.limits) {
        Ok(img) => img,
        Err(boxed) => {
            let (bc_err_file, defect) = *boxed;
            if !write_defect(errors, Some(&bc_err_file), &defect) {
                let _ = errors.write_all(b"mo: could not write the initialization defect\n");
                let _ = errors.flush();
            }
            return 70;
        }
    };

    run_loaded_main(
        cli,
        &image,
        main_fn,
        wire,
        Vec::new(),
        root_dir.as_ref(),
        state_dir.as_ref(),
        output,
        errors,
    )
}

pub(crate) fn find_core_entry(core: &CoreProgram, file: &BytecodeFile) -> Option<u32> {
    let Metadata::Source(meta) = &core.metadata else {
        return None;
    };
    for (i, f) in core.funs.iter().enumerate() {
        if f.name != core.entry {
            continue;
        }
        let target_name = &meta.funs[i].name;
        for (j, bc_fn) in file.functions.iter().enumerate() {
            if file.string(bc_fn.name) == target_name.as_str() {
                return Some(j as u32);
            }
        }
    }
    None
}

/// Loads compiled bytecode from a source compilation, runs global init and anchors, and
/// (when `cli.command == Command::Run`) runs `main` (`src/tools/run.c:mo_run_program`).
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "matches C mo_run_program pipeline boundary cleanly without wrapper allocation"
)]
pub fn run_program(
    cli: &Cli,
    program: &CheckedProgram,
    core: &CoreProgram,
    wire: &[u8],
    sources: &SourceMap,
    output: &mut dyn Write,
    errors: &mut dyn Write,
    diags: &mut DiagBag,
) -> i32 {
    let (root_dir, state_dir) = if cli.command == Command::Run {
        let Some(folders) = open_cli_folders(cli, diags) else {
            return 1;
        };
        folders
    } else {
        (None, None)
    };

    let bc_file = match load_bytecode(wire) {
        Ok(f) => f,
        Err(err) => {
            bytecode_error(
                diags,
                ErrorCode::ToolPipeline,
                "compiled bytecode could not be loaded",
                Some(err.reason),
            );
            return 1;
        }
    };

    let main_fn = find_core_entry(core, &bc_file);
    if cli.command == Command::Run
        && main_fn.is_some_and(|idx| main_starts_durable_actor(&bc_file, idx))
    {
        return refuse_durable_main(diags);
    }
    let anchors = program_has_anchors(program);
    let init_res = if anchors {
        Image::init_bounded(bc_file, cli.limits, MO_CLI_ANCHOR_INSTRUCTIONS)
    } else {
        Image::init(bc_file, cli.limits)
    };

    let image = match init_res {
        Ok(img) => img,
        Err(boxed) => {
            let (bc_err_file, defect) = *boxed;
            if anchors {
                let raw = render_defect_raw(&bc_err_file, &defect);
                let detail = if raw.len() <= MO_LIMIT_DEFECT_TEXT_SIZE as usize {
                    raw.as_str()
                } else {
                    "anchor execution could not complete; defect report unavailable"
                };
                let _ = diags.push(
                    Diagnostic::new(
                        ErrorCode::ToolAnchor,
                        Span::NONE,
                        "an anchor could not be checked",
                    )
                    .with_primary_text(detail),
                );
                return 1;
            }
            if !write_defect(errors, Some(&bc_err_file), &defect) {
                let _ = errors.write_all(b"mo: could not write the initialization defect\n");
                let _ = errors.flush();
            }
            return 70;
        }
    };

    if !check_anchors(&image, cli, sources, program, diags) {
        return 1;
    }

    if matches!(
        cli.command,
        Command::Check | Command::Emit | Command::Build | Command::Install
    ) {
        return 0;
    }

    let Some(main_fn) = main_fn else {
        bytecode_error(
            diags,
            ErrorCode::ToolPipeline,
            "compiled bytecode has no entry function",
            None,
        );
        return 1;
    };

    let source_bundle = if cli.record.is_some() {
        let Some((bundle, _)) = mo_service::upgrade::bundle::bundle_from_loaded_program(
            &program.modules,
            sources,
            false,
            false,
            diags,
        ) else {
            return 1;
        };
        bundle
    } else {
        Vec::new()
    };
    run_loaded_main(
        cli,
        &image,
        main_fn,
        wire,
        source_bundle,
        root_dir.as_ref(),
        state_dir.as_ref(),
        output,
        errors,
    )
}
