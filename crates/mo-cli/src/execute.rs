use std::io::{self, Write};
use std::path::PathBuf;
use std::thread;

use mo_base::{DiagBag, Diagnostic, SourceMap, Span};
use mo_bytecode::disassemble as disassemble_bytecode;
use mo_check::{
    LibraryMode, LoadOptions, check_program, default_embedded_library, load_program_bytes,
    load_program_bytes_with_black_box,
};
use mo_codegen::compile_services;
use mo_core::{check_program_services, print_program};
use mo_def::ErrorCode;
use mo_def::limits::{
    MO_CLI_CHECK_SIZE, MO_LIMIT_BYTECODE_TEXT_SIZE, MO_LIMIT_CHECK_CPU_SECONDS,
    MO_LIMIT_CHECK_MEMORY, MO_LIMIT_CORE_TEXT_SIZE, MO_LIMIT_FIX_ROUNDS, MO_LIMIT_STATECHART_DEPTH,
    MO_LIMIT_STATECHART_STATES, MO_SOURCE_STACK_SIZE,
};
use mo_lower::{LowerOptions, lower_services, lower_test_services, lower_with_options};

use crate::anchors::program_has_anchors;
use crate::cli::{Cli, Command, EmitKind};
use crate::fix::{apply_fixes, leave_given, refuse_fix};
use crate::format::format_files;
use crate::fs_util::{FileIdentity, bytes_to_path, lstat_regular, write_bytecode_file};
use crate::identity::{
    MO_EMBEDDED_GUIDE, MO_EMBEDDED_REFERENCE, MO_VERSION, default_library_root, executable_path,
    runtime_identity_digest, version_line,
};
use crate::index::render_program_index;
use crate::install::install_program;
use crate::render::{TestTotals, write_diagnostics, write_test_item, write_version};
use crate::run::{is_bytecode_path, run_bytecode, run_program};
use crate::test_cmd::{
    list_gates, run_bundle_test, run_gates, run_strength, run_tests, select_tests,
};

fn tool_error(diags: &mut DiagBag, code: ErrorCode, message: &str, detail: Option<&str>) {
    let mut d = Diagnostic::new(code, Span::NONE, message);
    if let Some(text) = detail {
        d = d.with_primary_text(text);
    }
    let _ = diags.push(d);
}

fn load_options_for(cli: &Cli) -> LoadOptions {
    let library = match &cli.library {
        Some(dir) => LibraryMode::Directory(bytes_to_path(dir).into_owned()),
        None => LibraryMode::Embedded {
            library: default_embedded_library(),
            entry_root: default_library_root(),
        },
    };
    LoadOptions {
        library,
        upgrade: false,
        syntax_arena_limit: MO_CLI_CHECK_SIZE as usize,
    }
}

struct PipelineOutcome {
    mistake: Option<String>,
    version: bool,
    totals: TestTotals,
    status: i32,
}

fn execute_pipeline(
    cli: &Cli,
    file_idx: usize,
    sources: &mut SourceMap,
    diags: &mut DiagBag,
    output: &mut dyn Write,
    errors: &mut dyn Write,
    version: bool,
) -> PipelineOutcome {
    let mut out = PipelineOutcome {
        mistake: None,
        version,
        totals: TestTotals::default(),
        status: 0,
    };

    let entry = cli.file(file_idx);
    if cli.command == Command::Run && is_bytecode_path(entry) {
        out.status = run_bytecode(cli, entry, output, errors, diags);
        return out;
    }

    let load_opts = load_options_for(cli);
    let Some(modules) = (if cli.command == Command::Test {
        load_program_bytes_with_black_box(sources, entry, &load_opts, diags)
    } else {
        load_program_bytes(sources, entry, &load_opts, diags)
    }) else {
        return out;
    };
    if diags.has_any() {
        return out;
    }

    let entry_module_span = modules.modules[0].syntax.span;
    let Some(program) = check_program(Some(sources), modules, diags) else {
        return out;
    };
    if diags.has_any() {
        return out;
    }

    let mut entry_service = None;
    for (idx, service) in program.services.iter().enumerate() {
        if service.module.0 == 0 && service.is_durable {
            entry_service = Some(idx);
            if matches!(
                cli.command,
                Command::Run | Command::Install | Command::Build
            ) && program.entry.function.is_none()
            {
                let span = program
                    .modules
                    .module(service.module)
                    .syntax
                    .tree
                    .node(service.syntax)
                    .span;
                let message = if cli.command == Command::Build {
                    "mo build does not start durable actors; use mo serve"
                } else {
                    "mo run does not start durable actors; use mo serve"
                };
                let _ = diags.push(
                    Diagnostic::new(ErrorCode::ToolServiceUnavailable, span, message)
                        .with_primary_text(message),
                );
                return out;
            }
        }
    }

    if (matches!(
        cli.command,
        Command::Run | Command::Install | Command::Build
    ) || (cli.command == Command::Emit && !cli.emit_tests && entry_service.is_none()))
        && program.entry.function.is_none()
    {
        let message = "the entry module has no main function";
        let _ = diags.push(
            Diagnostic::new(ErrorCode::MainContract, entry_module_span, message)
                .with_primary_text(message)
                .with_reason("main declares the program's entry (reference 11.2)."),
        );
        return out;
    }

    if cli.command == Command::Test {
        if let Some(strength_bytes) = &cli.strength {
            let strength_dir = String::from_utf8_lossy(strength_bytes);
            let mut mistake = None;
            run_strength(
                cli,
                &strength_dir,
                &load_opts.library,
                &program,
                sources,
                output,
                diags,
                &mut out.totals,
                &mut out.version,
                &mut mistake,
            );
            out.mistake = mistake.map(str::to_owned);
            return out;
        }
        let Some(selection) = select_tests(&program, cli, diags) else {
            return out;
        };
        if let Some(mistake) = selection.mistake {
            out.mistake = Some(mistake);
            return out;
        }
        if cli.json {
            out.version = write_version(output, cli.command);
            if !out.version {
                out.status = 1;
                return out;
            }
        }
        if cli.list {
            for obs in &selection.items {
                if !write_test_item(output, cli.json, sources, obs) {
                    tool_error(
                        diags,
                        ErrorCode::ToolPipeline,
                        "test inventory could not be written",
                        None,
                    );
                    return out;
                }
            }
            if cli.mutants {
                list_gates(cli, &program, sources, cli.json, output, diags);
            }
            return out;
        }
        if cli.mutants {
            run_gates(
                cli,
                &program,
                sources,
                &selection,
                output,
                diags,
                &mut out.totals,
            );
            if cli.receipt {
                let (files, sha) = mo_test::compute_program_sha256(&program, sources);
                let text = if cli.json {
                    mo_test::render_test_receipt_json(&files, &sha, &out.totals, diags.has_any())
                } else {
                    mo_test::render_test_receipt_text(&files, &sha, &out.totals, diags.has_any())
                };
                if output.write_all(text.as_bytes()).is_err() || output.flush().is_err() {
                    let _ = diags.push(Diagnostic::new(
                        ErrorCode::ToolPipeline,
                        Span::NONE,
                        "could not write verification receipt",
                    ));
                }
            }
            return out;
        }
        run_tests(
            cli,
            &program,
            sources,
            &selection,
            output,
            diags,
            &mut out.totals,
        );
        if cli.receipt {
            let (files, sha) = mo_test::compute_program_sha256(&program, sources);
            let text = if cli.json {
                mo_test::render_test_receipt_json(&files, &sha, &out.totals, diags.has_any())
            } else {
                mo_test::render_test_receipt_text(&files, &sha, &out.totals, diags.has_any())
            };
            if output.write_all(text.as_bytes()).is_err() || output.flush().is_err() {
                let _ = diags.push(Diagnostic::new(
                    ErrorCode::ToolPipeline,
                    Span::NONE,
                    "could not write verification receipt",
                ));
            }
        }
        return out;
    }

    let anchors = program_has_anchors(&program);
    let lowered_opt = if cli.emit_tests {
        lower_test_services(&program, Some(sources), diags)
    } else if cli.command == Command::Build {
        let options = LowerOptions {
            include_services: true,
            reachable_library: true,
            ..LowerOptions::default()
        };
        lower_with_options(&program, Some(sources), &options, diags)
    } else {
        lower_services(&program, Some(sources), diags)
    };
    let Some(lowered) = lowered_opt else {
        return out;
    };
    if diags.has_any() {
        return out;
    }
    let services_opt = (!lowered.services.items.is_empty()).then_some(&lowered.services);
    if !check_program_services(&lowered.arena, &lowered.program, services_opt, diags) {
        return out;
    }

    let checking = matches!(cli.command, Command::Check | Command::Fix);
    let emitting = cli.command == Command::Emit;
    let installing = cli.command == Command::Install;
    let building = cli.command == Command::Build;
    if checking && cli.emit == EmitKind::None && !cli.reuse && !anchors {
        return out;
    }

    let mut wire = Vec::new();
    if anchors
        || cli.command == Command::Run
        || cli.emit == EmitKind::Bytecode
        || cli.reuse
        || emitting
        || installing
        || building
    {
        let Some(compiled) =
            compile_services(&lowered.arena, &lowered.program, services_opt, diags)
        else {
            return out;
        };
        wire = compiled;
    }

    if anchors || cli.command == Command::Run || installing {
        out.status = run_program(
            cli,
            &program,
            &lowered.program,
            &wire,
            sources,
            output,
            errors,
            diags,
        );
        if out.status != 0 || diags.has_any() {
            return out;
        }
    }

    let mut printed: Option<Vec<u8>> = None;
    if cli.reuse {
        match mo_bytecode::load(&wire) {
            Ok(file) => match crate::reuse::render(&file, cli.json) {
                Ok(report) => printed = Some(report),
                Err(_) => tool_error(
                    diags,
                    ErrorCode::ToolPipeline,
                    "reuse report exceeds its output budget",
                    None,
                ),
            },
            Err(err) => tool_error(
                diags,
                ErrorCode::ToolPipeline,
                "compiled bytecode could not be verified",
                Some(err.reason),
            ),
        }
    } else if cli.emit == EmitKind::Symbols {
        printed = Some(render_program_index(&program, sources).into_bytes());
    } else if cli.emit == EmitKind::Core {
        match print_program(&lowered.arena, &lowered.program) {
            Ok(text) if (text.len() as u64) <= MO_LIMIT_CORE_TEXT_SIZE => {
                printed = Some(text.into_bytes());
            }
            _ => {
                tool_error(
                    diags,
                    ErrorCode::ToolPipeline,
                    "Core text exceeds its output budget",
                    None,
                );
            }
        }
    } else if cli.emit == EmitKind::Bytecode {
        match disassemble_bytecode(&wire) {
            Ok(text) if (text.len() as u64) <= MO_LIMIT_BYTECODE_TEXT_SIZE => {
                printed = Some(text.into_bytes());
            }
            Ok(_) => {
                tool_error(
                    diags,
                    ErrorCode::ToolPipeline,
                    "bytecode text could not be emitted",
                    Some("bytecode text exceeds MO_LIMIT_BYTECODE_TEXT_SIZE"),
                );
            }
            Err(err) => {
                tool_error(
                    diags,
                    ErrorCode::ToolPipeline,
                    "bytecode text could not be emitted",
                    Some(err.reason),
                );
            }
        }
    }

    if emitting
        && !diags.has_any()
        && let Some(out_path) = &cli.output
    {
        write_bytecode_file(out_path, sources, &wire, diags);
    }
    if building && !diags.has_any() {
        if crate::run::wire_starts_durable_actor(&wire) {
            let message = "mo build does not start durable actors; use mo serve";
            let _ = diags.push(
                Diagnostic::new(
                    ErrorCode::ToolServiceUnavailable,
                    entry_module_span,
                    message,
                )
                .with_primary_text(message),
            );
            return out;
        }
        crate::build_cmd::write(cli, sources, &wire, output, diags);
    }
    if installing && !diags.has_any() {
        install_program(cli, sources, &wire, output, diags);
    }
    if let Some(bytes) = printed
        && !diags.has_any()
        && (output.write_all(&bytes).is_err() || output.flush().is_err())
    {
        tool_error(
            diags,
            ErrorCode::ToolPipeline,
            "compiled output could not be written",
            None,
        );
    }

    out
}

const CHECK_AGAIN: i32 = -1;

pub(crate) fn run_on_source_stack<F, R>(f: F) -> Result<R, String>
where
    F: FnOnce() -> R + Send,
    R: Send,
{
    let clock_mode = mo_test::deadline::thread_clock_mode();
    thread::scope(|scope| {
        let builder = thread::Builder::new()
            .name("mo-source".to_string())
            .stack_size(MO_SOURCE_STACK_SIZE as usize);
        let handle = builder
            .spawn_scoped(scope, move || {
                mo_test::set_thread_clock_mode(clock_mode);
                f()
            })
            .map_err(|e| crate::fs_util::io_error_message(&e))?;
        handle
            .join()
            .map_err(|_| "source pipeline thread panicked".to_string())
    })
}

fn check_program_cmd(
    cli: &Cli,
    file_idx: usize,
    output: &mut (dyn Write + Send),
    errors: &mut (dyn Write + Send),
    version: bool,
    fixing: Option<&FileIdentity>,
    given: Option<&[(u64, u64)]>,
) -> i32 {
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();

    let work = match run_on_source_stack(|| {
        execute_pipeline(
            cli,
            file_idx,
            &mut sources,
            &mut diags,
            output,
            errors,
            version,
        )
    }) {
        Ok(w) => w,
        Err(reason) => {
            tool_error(
                &mut diags,
                ErrorCode::ToolSourceStack,
                "could not prepare the source pipeline stack",
                Some(&reason),
            );
            PipelineOutcome {
                mistake: None,
                version,
                totals: TestTotals::default(),
                status: 0,
            }
        }
    };

    let status = if let Some(original) = fixing {
        let path = cli.file(file_idx);
        match apply_fixes(path, original, &sources, &mut diags) {
            Ok(true) => CHECK_AGAIN,
            Ok(false) => 0,
            Err(problem) => refuse_fix(path, &problem, output, errors),
        }
    } else if let Some(mistake) = work.mistake {
        let _ = writeln!(errors, "{mistake}");
        let _ = errors.flush();
        2
    } else if cli.emit == EmitKind::Symbols && !diags.has_any() && work.status == 0 {
        0
    } else if cli.json && !work.version && work.status != 0 && cli.command == Command::Test {
        let _ = errors.write_all(b"mo: could not write version record\n");
        let _ = errors.flush();
        1
    } else if cli.json && !work.version && !write_version(output, cli.command) {
        1
    } else {
        if let Some(given_list) = given {
            leave_given(cli, file_idx, given_list, &sources, &mut diags);
        }
        write_diagnostics(
            output,
            errors,
            cli.json,
            cli.command,
            &sources,
            &mut diags,
            Some(&work.totals),
        )
    };

    if status != 0 { status } else { work.status }
}

fn fix_files(cli: &Cli, output: &mut (dyn Write + Send), errors: &mut (dyn Write + Send)) -> i32 {
    let mut status = 0i32;
    for i in 0..cli.files.len() {
        if cli.dry_run {
            break;
        }
        let mut result = CHECK_AGAIN;
        for _ in 0..MO_LIMIT_FIX_ROUNDS {
            if result != CHECK_AGAIN {
                break;
            }
            let Some(st) = lstat_regular(cli.file(i)) else {
                break;
            };
            result = check_program_cmd(cli, i, output, errors, false, Some(&st), None);
        }
        if result > status {
            status = result;
        }
    }

    let given: Vec<(u64, u64)> = (0..cli.files.len())
        .map(|i| lstat_regular(cli.file(i)).map_or((0, 0), |st| (st.dev, st.ino)))
        .collect();

    for i in 0..cli.files.len() {
        let path = cli.file(i);
        let result = if lstat_regular(path).is_some() {
            check_program_cmd(cli, i, output, errors, false, None, Some(&given))
        } else {
            refuse_fix(
                path,
                "fix needs a readable regular file, not a symlink or special file",
                output,
                errors,
            )
        };
        if result > status {
            status = result;
        }
    }
    status
}

fn write_doc(cli: &Cli, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    let query = cli.files.first().map(|text| std::str::from_utf8(text));
    let doc = match query {
        Some(Err(_)) => None,
        _ if cli.reference => None,
        _ => crate::doc::lookup(query.and_then(Result::ok), cli.list, cli.json),
    };
    let Some(doc) = doc else {
        let _ = writeln!(errors, "mo: unknown documentation query");
        let _ = errors.flush();
        return 2;
    };
    i32::from(
        output
            .write_all(doc.as_bytes())
            .and_then(|()| output.flush())
            .is_err(),
    )
}

#[cfg(not(unix))]
fn deferred_command_error(errors: &mut dyn Write, label: &str, slice: &str) -> i32 {
    let _ = writeln!(
        errors,
        "mo: {label} is not yet implemented in the pure-Rust CLI (scheduled for Phase 3 {slice})"
    );
    let _ = errors.flush();
    1
}

fn parse_actor_flag<'a>(cli: &'a Cli, errors: &mut dyn Write) -> Result<Option<&'a str>, i32> {
    let Some(raw) = cli.actor.as_deref() else {
        return Ok(None);
    };
    match std::str::from_utf8(raw) {
        Ok(s) => Ok(Some(s)),
        Err(_) => {
            let _ = writeln!(errors, "mo: --actor is not valid UTF-8");
            let _ = errors.flush();
            Err(2)
        }
    }
}

#[must_use]
pub fn execute_cli(
    cli: &Cli,
    output: &mut (dyn Write + Send),
    errors: &mut (dyn Write + Send),
) -> i32 {
    if cli.help || cli.command == Command::Help {
        let target = match cli.command {
            Command::Help => None,
            other => Some(other),
        };
        let help = crate::cli::format_help(target);
        let ok = output.write_all(help.as_bytes()).is_ok() && output.flush().is_ok();
        if !ok {
            let _ = errors.write_all(b"mo: could not write help\n");
            let _ = errors.flush();
            return 1;
        }
        return 0;
    }
    let mut resolved;
    let cli = if cli.files.is_empty() && matches!(cli.command, Command::Check | Command::Test) {
        let Ok(dir) = std::env::current_dir() else {
            let _ = writeln!(errors, "mo: cannot determine the current directory");
            return 1;
        };
        let mut diags = DiagBag::new();
        let Some(entry) = mo_check::load::project_entry(&dir, &mut diags) else {
            if !diags.has_any() {
                let _ = writeln!(
                    errors,
                    "mo {} needs a file or [package] entry in mo.toml",
                    cli.command.as_str()
                );
                return 2;
            }
            if cli.json && !write_version(output, cli.command) {
                return 1;
            }
            return write_diagnostics(
                output,
                errors,
                cli.json,
                cli.command,
                &SourceMap::new(),
                &mut diags,
                Some(&TestTotals::default()),
            );
        };
        resolved = cli.clone();
        resolved.files.push(entry);
        &resolved
    } else {
        cli
    };
    if cli.source_bundle {
        if cli.command == Command::Test {
            if cli.rlimit_child || cli.confine_child {
                mo_host::confine::enter_own_process_group();
            }
            let apply_limits = if cli.confine_child {
                mo_host::confine::apply_child_rlimits
            } else {
                mo_host::confine::apply_unconfined_sandbox_rlimits
            };
            if cli.rlimit_child
                && let Err(step) = apply_limits(MO_LIMIT_CHECK_MEMORY, MO_LIMIT_CHECK_CPU_SECONDS)
            {
                let _ = writeln!(errors, "mo: cannot confine the child: {step}");
                let _ = errors.flush();
                return 125;
            }
            let load_opts = load_options_for(cli);
            if cli.confine_child {
                let exe = std::env::current_exe()
                    .ok()
                    .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
                    .unwrap_or_else(|| PathBuf::from("/proc/self/exe"));
                let bundle_path = bytes_to_path(cli.file(0));
                let work_dir = bundle_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| std::path::Path::new("."));
                let old_bundle = cli.old_bundle.as_deref().map(bytes_to_path);
                let ctx_in = cli.compile_context.as_deref().map(bytes_to_path);
                let lib_dir = cli.library.as_deref().map(bytes_to_path);
                let mut read_files: Vec<&std::path::Path> = vec![bundle_path.as_ref()];
                if let Some(ref p) = old_bundle {
                    read_files.push(p.as_ref());
                }
                if let Some(ref p) = ctx_in {
                    read_files.push(p.as_ref());
                }
                if let Err(step) = mo_host::confine::confine_compile_child(
                    &exe,
                    work_dir,
                    lib_dir.as_deref(),
                    &read_files,
                ) {
                    let _ = writeln!(errors, "mo: cannot confine the child: {step}");
                    let _ = errors.flush();
                    return 125;
                }
            }
            let mut sources = SourceMap::new();
            let mut diags = DiagBag::new();
            let run_res = run_on_source_stack(|| {
                run_bundle_test(cli, &load_opts.library, &mut sources, &mut diags);
            });
            if let Err(reason) = run_res {
                tool_error(
                    &mut diags,
                    ErrorCode::ToolSourceStack,
                    "could not prepare the source pipeline stack",
                    Some(&reason),
                );
            }
            return write_diagnostics(
                output,
                errors,
                false,
                Command::Emit,
                &sources,
                &mut diags,
                None,
            );
        }
        if cli.command == Command::Emit {
            let bundle_path = bytes_to_path(cli.file(0));
            let Some(out_raw) = cli.output.as_deref() else {
                let _ = writeln!(errors, "emit needs -o FILE: \"emit\"");
                return 2;
            };
            let out_path = bytes_to_path(out_raw);
            let old_bundle = cli.old_bundle.as_deref().map(bytes_to_path);
            let migration = match cli.migration.as_deref() {
                None => None,
                Some(raw) => match std::str::from_utf8(raw) {
                    Ok(s) => Some(s),
                    Err(_) => {
                        let _ = writeln!(errors, "mo diff: --migrate must be valid UTF-8");
                        let _ = errors.flush();
                        return 2;
                    }
                },
            };
            let ctx_in = cli.compile_context.as_deref().map(bytes_to_path);
            let ctx_out_buf = {
                let mut os = out_path.as_os_str().to_os_string();
                os.push(".context");
                PathBuf::from(os)
            };
            let lib_dir = cli.library.as_deref().map(bytes_to_path);
            let actor = match parse_actor_flag(cli, errors) {
                Ok(a) => a,
                Err(rc) => return rc,
            };
            let build_digest = runtime_identity_digest().unwrap_or([0u8; 32]);
            return mo_service::upgrade::compile::execute_emit_bundle_for(
                bundle_path.as_ref(),
                out_path.as_ref(),
                old_bundle.as_deref(),
                migration,
                ctx_in.as_deref(),
                Some(ctx_out_buf.as_path()),
                lib_dir.as_deref(),
                actor,
                build_digest,
                cli.rlimit_child,
                cli.confine_child,
                errors,
            );
        }
        let _ = writeln!(errors, "mo: --bundle is only supported on emit and test");
        let _ = errors.flush();
        return 2;
    }
    if cli.command == Command::Check && cli.recipe.is_some() {
        return run_on_source_stack(|| crate::recipe_cmd::run_recipe_check(cli, output, errors))
            .unwrap_or_else(|reason| {
                let _ = writeln!(
                    errors,
                    "mo check --recipe: could not prepare pipeline stack: {reason}"
                );
                1
            });
    }
    if let Some(old_raw) = cli.upgrade_from.as_deref() {
        let old_path = bytes_to_path(old_raw);
        let migration = cli
            .migration
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok());
        let actor = match parse_actor_flag(cli, errors) {
            Ok(a) => a,
            Err(rc) => return rc,
        };
        let lib_dir = cli.library.as_deref().map(bytes_to_path);
        let build_digest = runtime_identity_digest().unwrap_or([0u8; 32]);
        let opts = mo_service::upgrade::commands::UpgradeCheckOptions {
            candidate_path: cli.file(0),
            old_path: old_path.as_ref(),
            actor,
            migration,
            migration_file: cli.migration_file.as_deref(),
            library: lib_dir.as_deref(),
            json: cli.json,
            build_digest,
        };
        return mo_service::upgrade::commands::run_upgrade_check(&opts, output, errors);
    }
    match cli.command {
        Command::Mcp => return crate::mcp_cmd::run_mcp(cli, output, errors),
        Command::Lsp => return crate::lsp_cmd::run_lsp(cli, output, errors),
        Command::Deps => return crate::deps_cmd::run_deps(cli, output, errors),
        Command::Kit => return crate::kit_cmd::run_kit(cli, output, errors),
        Command::Statechart => return run_statechart_cmd(cli, output, errors),
        Command::Bench => return crate::bench_cmd::run_bench(cli, output, errors),
        Command::Rewind => {
            return run_on_source_stack(|| crate::rewind_cmd::run_rewind(cli, output, errors))
                .unwrap_or_else(|reason| {
                    let _ = writeln!(
                        errors,
                        "mo rewind: could not prepare pipeline stack: {reason}"
                    );
                    1
                });
        }
        Command::Serve => {
            #[cfg(unix)]
            {
                let actor = match parse_actor_flag(cli, errors) {
                    Ok(a) => a,
                    Err(rc) => return rc,
                };
                let lib_dir = cli.library.as_deref().map(bytes_to_path);
                let Some(data_raw) = cli.data.as_deref() else {
                    let _ = writeln!(errors, "serve needs --data DIR: \"serve\"");
                    let _ = errors.flush();
                    return 2;
                };
                let data_dir = bytes_to_path(data_raw);
                let is_hybrid = if cli.files.len() == 1 && actor.is_none() {
                    mo_service::hybrid_serve::probe_entry_hybrid(cli.file(0), lib_dir.as_deref())
                } else if cli.files.is_empty() {
                    match mo_service::hybrid_serve::probe_data_dir_hybrid(data_dir.as_ref(), actor)
                    {
                        Ok(v) => v,
                        Err((rc, msg)) => {
                            let _ = writeln!(errors, "{msg}");
                            let _ = errors.flush();
                            return rc;
                        }
                    }
                } else {
                    false
                };
                let bind_host = cli
                    .bind_host
                    .as_deref()
                    .and_then(|b| std::str::from_utf8(b).ok());
                let allow_host = cli
                    .allow_host
                    .as_deref()
                    .and_then(|b| std::str::from_utf8(b).ok());
                let admin_socket = cli.admin_socket.as_deref().map(bytes_to_path);
                let ready_file = cli.ready_file.as_deref().map(bytes_to_path);
                let migration = cli
                    .migration
                    .as_deref()
                    .and_then(|b| std::str::from_utf8(b).ok());
                if is_hybrid {
                    let executable = executable_path()
                        .map(|b| bytes_to_path(&b).into_owned())
                        .or_else(|| std::env::current_exe().ok())
                        .unwrap_or_else(|| PathBuf::from("mo"));
                    let build_digest = runtime_identity_digest().unwrap_or([0u8; 32]);
                    let opts = mo_service::hybrid_serve::HybridServeOptions {
                        entry_file: (!cli.files.is_empty()).then(|| cli.file(0)),
                        data_dir: data_dir.as_ref(),
                        port: cli.has_port.then_some(cli.port),
                        bind: bind_host,
                        allow_host,
                        admin_socket: admin_socket.as_deref(),
                        ready_file: ready_file.as_deref(),
                        library: lib_dir.as_deref(),
                        upgrade: cli.upgrade,
                        adopt: cli.adopt,
                        migration,
                        migration_file: cli.migration_file.as_deref(),
                        unconfined: cli.unconfined,
                        limits: cli.limits,
                        schedulers: cli.schedulers.map(|n| n as usize),
                        engine: cli.engine,
                        executable,
                        build_digest,
                    };
                    return mo_service::hybrid_serve::run_serve_hybrid(&opts, output, errors);
                }
                if !cli.has_port {
                    let _ = writeln!(errors, "serve needs --port N: \"serve\"");
                    let _ = errors.flush();
                    return 2;
                }
                let executable = executable_path()
                    .map(|b| bytes_to_path(&b).into_owned())
                    .or_else(|| std::env::current_exe().ok())
                    .unwrap_or_else(|| PathBuf::from("mo"));
                let build_digest = runtime_identity_digest().unwrap_or([0u8; 32]);
                let opts = mo_service::serve::ServeOptions {
                    entry_file: (!cli.files.is_empty()).then(|| cli.file(0)),
                    actor,
                    data_dir: data_dir.as_ref(),
                    port: cli.port,
                    bind: bind_host,
                    allow_host,
                    admin_socket: admin_socket.as_deref(),
                    ready_file: ready_file.as_deref(),
                    library: lib_dir.as_deref(),
                    upgrade: cli.upgrade,
                    adopt: cli.adopt,
                    migration,
                    migration_file: cli.migration_file.as_deref(),
                    unconfined: cli.unconfined,
                    limits: cli.limits,
                    engine: cli.engine,
                    executable,
                    build_digest,
                };
                return mo_service::serve::run_serve_service(&opts, output, errors);
            }
            #[cfg(not(unix))]
            {
                return deferred_command_error(errors, "serve", "Unix platforms only");
            }
        }
        Command::Fetch => {
            #[cfg(unix)]
            {
                let Some(sock_raw) = cli.admin_socket.as_deref() else {
                    let _ = writeln!(
                        errors,
                        "usage: mo fetch --admin-socket PATH --export state|failure ID --out FILE"
                    );
                    return 2;
                };
                let Some(out_raw) = cli.output.as_deref() else {
                    let _ = writeln!(
                        errors,
                        "usage: mo fetch --admin-socket PATH --export state|failure ID --out FILE"
                    );
                    return 2;
                };
                let actor = match parse_actor_flag(cli, errors) {
                    Ok(a) => a,
                    Err(rc) => return rc,
                };
                let sock_path = bytes_to_path(sock_raw);
                let out_path = bytes_to_path(out_raw);
                let opts = mo_service::fetch::FetchOptions {
                    admin_socket: sock_path.as_ref(),
                    actor,
                    output_path: out_path.as_ref(),
                    failure_id: (cli.fetch_failure > 0).then_some(cli.fetch_failure),
                    json: cli.json,
                };
                return mo_service::fetch::run_fetch(&opts, output, errors);
            }
            #[cfg(not(unix))]
            {
                return deferred_command_error(errors, "fetch", "Unix platforms only");
            }
        }
        Command::Push => {
            #[cfg(unix)]
            {
                let Some(sock_raw) = cli.admin_socket.as_deref() else {
                    let _ = writeln!(
                        errors,
                        "usage: mo push FILE --admin-socket PATH [--base DIGEST] [--migrate Module.function [--migrate-file FILE]] [--json]"
                    );
                    return 2;
                };
                let actor = match parse_actor_flag(cli, errors) {
                    Ok(a) => a,
                    Err(rc) => return rc,
                };
                let sock_path = bytes_to_path(sock_raw);
                let base_hex = cli
                    .push_base
                    .as_deref()
                    .and_then(|b| std::str::from_utf8(b).ok());
                let migration = cli
                    .migration
                    .as_deref()
                    .and_then(|b| std::str::from_utf8(b).ok());
                let lib_dir = cli.library.as_deref().map(bytes_to_path);
                let opts = mo_service::upgrade::commands::PushOptions {
                    candidate_path: cli.file(0),
                    admin_socket: sock_path.as_ref(),
                    actor,
                    base_hex,
                    migration,
                    migration_file: cli.migration_file.as_deref(),
                    force_purge: cli.force_purge,
                    library: lib_dir.as_deref(),
                    json: cli.json,
                };
                return mo_service::upgrade::commands::run_push(&opts, output, errors);
            }
            #[cfg(not(unix))]
            {
                return deferred_command_error(errors, "push", "Unix platforms only");
            }
        }
        Command::Replay => {
            if cli.files.len() == 1
                && mo_host::trace::is_trace_file(bytes_to_path(cli.file(0)).as_ref())
            {
                let trace_path = bytes_to_path(cli.file(0)).into_owned();
                let out_path = cli.output.as_deref().map(bytes_to_path);
                let lib_dir = cli.library.as_deref().map(bytes_to_path);
                let opts = mo_upgrade::TraceReplayOptions {
                    trace_path: trace_path.as_path(),
                    revised_file: cli.revised.as_deref(),
                    to_test: cli.to_test,
                    output_file: out_path.as_deref(),
                    json: cli.json,
                    library: lib_dir.as_deref(),
                    version: MO_VERSION,
                };
                return run_on_source_stack(|| mo_upgrade::run_trace_replay(&opts, output, errors))
                    .unwrap_or_else(|reason| {
                        let _ = writeln!(
                            errors,
                            "mo replay: could not prepare pipeline stack: {reason}"
                        );
                        1
                    });
            }
            let actor = match parse_actor_flag(cli, errors) {
                Ok(a) => a,
                Err(rc) => return rc,
            };
            let data_dir = cli.data.as_deref().map(bytes_to_path);
            let artifact = cli.artifact.as_deref().map(bytes_to_path);
            let lib_dir = cli.library.as_deref().map(bytes_to_path);
            let build_digest = runtime_identity_digest().unwrap_or([0u8; 32]);
            let opts = mo_upgrade::ReplayOptions {
                file: (!cli.files.is_empty()).then(|| cli.file(0)),
                failure_id: cli.failure,
                data_dir: data_dir.as_deref(),
                actor,
                artifact: artifact.as_deref(),
                revised: cli.revised.as_deref(),
                recover: cli.recover,
                json: cli.json,
                library: lib_dir.as_deref(),
                version: MO_VERSION,
                build_digest,
            };
            return run_on_source_stack(|| mo_upgrade::run_replay(&opts, output, errors))
                .unwrap_or_else(|reason| {
                    let _ = writeln!(
                        errors,
                        "mo replay: could not prepare pipeline stack: {reason}"
                    );
                    1
                });
        }
        Command::Query => {
            let Some(fn_raw) = cli.function.as_deref() else {
                let _ = writeln!(errors, "mo query: missing query function name");
                return 2;
            };
            let Ok(function) = std::str::from_utf8(fn_raw) else {
                let _ = writeln!(errors, "mo query: function name is not valid UTF-8");
                return 2;
            };
            let actor = match parse_actor_flag(cli, errors) {
                Ok(a) => a,
                Err(rc) => return rc,
            };
            let data_dir = cli.data.as_deref().map(bytes_to_path);
            let artifact = cli.artifact.as_deref().map(bytes_to_path);
            let admin_socket = cli.admin_socket.as_deref().map(bytes_to_path);
            let lib_dir = cli.library.as_deref().map(bytes_to_path);
            let build_digest = runtime_identity_digest().unwrap_or([0u8; 32]);
            let opts = mo_upgrade::QueryOptions {
                file: cli.file(0),
                function,
                failure_id: cli.failure,
                data_dir: data_dir.as_deref(),
                actor,
                artifact: artifact.as_deref(),
                admin_socket: admin_socket.as_deref(),
                recover: cli.recover,
                json: cli.json,
                library: lib_dir.as_deref(),
                limits: cli.limits,
                max_work: cli.max_work,
                version: MO_VERSION,
                build_digest,
            };
            return run_on_source_stack(|| mo_upgrade::run_query(&opts, output, errors))
                .unwrap_or_else(|reason| {
                    let _ = writeln!(
                        errors,
                        "mo query: could not prepare pipeline stack: {reason}"
                    );
                    1
                });
        }
        Command::Rehearse => {
            let (Some(art_raw), Some(old_raw), Some(cand_raw)) = (
                cli.artifact.as_deref(),
                cli.old_bundle.as_deref(),
                cli.candidate.as_deref(),
            ) else {
                let _ = writeln!(
                    errors,
                    "usage: mo rehearse --artifact FILE --old-bundle FILE --candidate FILE [--migrate M [--migrate-file FILE]] [--context FILE] [--json]"
                );
                return 2;
            };
            let actor = match parse_actor_flag(cli, errors) {
                Ok(a) => a,
                Err(rc) => return rc,
            };
            let artifact = bytes_to_path(art_raw);
            let old_bundle = bytes_to_path(old_raw);
            let candidate = bytes_to_path(cand_raw);
            let migration = match cli.migration.as_deref() {
                None => None,
                Some(raw) => match std::str::from_utf8(raw) {
                    Ok(s) => Some(s),
                    Err(_) => {
                        let _ = writeln!(errors, "mo diff: --migrate must be valid UTF-8");
                        let _ = errors.flush();
                        return 2;
                    }
                },
            };
            let compile_context = cli.compile_context.as_deref().map(bytes_to_path);
            let lib_dir = cli.library.as_deref().map(bytes_to_path);
            let build_digest = runtime_identity_digest().unwrap_or([0u8; 32]);
            let opts = mo_upgrade::RehearseOptions {
                artifact: artifact.as_ref(),
                old_bundle: old_bundle.as_ref(),
                candidate: candidate.as_ref(),
                actor,
                migration,
                migration_file: cli.migration_file.as_deref(),
                compile_context: compile_context.as_deref(),
                library: lib_dir.as_deref(),
                json: cli.json,
                build_digest,
            };
            return run_on_source_stack(|| mo_upgrade::run_rehearse(&opts, output, errors))
                .unwrap_or_else(|reason| {
                    let _ = writeln!(
                        errors,
                        "mo rehearse: could not prepare pipeline stack: {reason}"
                    );
                    1
                });
        }
        Command::History => {
            let actor = match parse_actor_flag(cli, errors) {
                Ok(a) => a,
                Err(rc) => return rc,
            };
            let folder_cow = String::from_utf8_lossy(cli.file(0));
            let build_digest = runtime_identity_digest().unwrap_or([0u8; 32]);
            let opts = mo_service::history::HistoryOptions {
                folder: folder_cow.as_ref(),
                actor,
                recover: cli.recover,
                json: cli.json,
                version: MO_VERSION,
                build_digest,
            };
            return mo_service::history::run_history(&opts, output, errors);
        }
        Command::Diff => {
            let lib_dir = cli.library.as_deref().map(bytes_to_path);
            let data_dir = cli.data.as_deref().map(bytes_to_path);
            let migration = match cli.migration.as_deref() {
                None => None,
                Some(raw) => match std::str::from_utf8(raw) {
                    Ok(s) => Some(s),
                    Err(_) => {
                        let _ = writeln!(errors, "mo diff: --migrate must be valid UTF-8");
                        let _ = errors.flush();
                        return 2;
                    }
                },
            };
            let (old_file, new_file) = if cli.files.len() == 2 {
                (Some(cli.file(0)), cli.file(1))
            } else {
                (None, cli.file(0))
            };
            let opts = mo_upgrade::DiffOptions {
                old_file,
                new_file,
                data_dir: data_dir.as_deref(),
                migration,
                migration_file: cli.migration_file.as_deref(),
                allow_alarms: cli.allow_alarms,
                json: cli.json,
                library: lib_dir.as_deref(),
                version: MO_VERSION,
            };
            return run_on_source_stack(|| mo_upgrade::run_diff(&opts, output, errors))
                .unwrap_or_else(|reason| {
                    let _ = writeln!(
                        errors,
                        "mo diff: could not prepare pipeline stack: {reason}"
                    );
                    1
                });
        }
        Command::Version => {
            let ok = writeln!(output, "{}", version_line()).is_ok() && output.flush().is_ok();
            if !ok {
                let _ = errors.write_all(b"mo: could not write version\n");
                let _ = errors.flush();
                return 1;
            }
            return 0;
        }
        Command::Help => return 0,
        Command::Doc => return write_doc(cli, output, errors),
        Command::Guide => {
            let data = if cli
                .files
                .first()
                .is_some_and(|query| query == b"operations")
                && !cli.reference
            {
                crate::doc::OPERATIONS.as_bytes()
            } else if !cli.files.is_empty() {
                return write_doc(cli, output, errors);
            } else if cli.reference {
                MO_EMBEDDED_REFERENCE.as_bytes()
            } else {
                if MO_EMBEDDED_GUIDE.is_empty() {
                    let _ = errors.write_all(
                        b"the agent guide isn't written yet; use mo guide --reference\n",
                    );
                    let _ = errors.flush();
                    return 1;
                }
                MO_EMBEDDED_GUIDE.as_bytes()
            };
            let res = output.write_all(data).and_then(|()| output.flush());
            return match res {
                Ok(()) => 0,
                Err(err) if err.kind() == io::ErrorKind::BrokenPipe => 0,
                Err(_) => {
                    let _ = errors.write_all(b"mo: could not write guide\n");
                    let _ = errors.flush();
                    1
                }
            };
        }
        Command::Format => {
            return format_files(cli, output, errors);
        }
        Command::Fix => {
            return fix_files(cli, output, errors);
        }
        Command::Run if cli.watch => {
            return crate::watch_run::run_watch(cli, output, errors);
        }
        Command::Run if cli.sandbox => {
            return crate::sandbox_exec::run_sandbox_run(cli, output, errors);
        }
        Command::Check
        | Command::Run
        | Command::Test
        | Command::Emit
        | Command::Build
        | Command::Install => {}
    }

    let version = cli.json
        && cli.command != Command::Test
        && cli.command != Command::Query
        && cli.emit != EmitKind::Symbols;
    if version && !write_version(output, cli.command) {
        let _ = errors.write_all(b"mo: could not write version record\n");
        let _ = errors.flush();
        return 1;
    }
    check_program_cmd(cli, 0, output, errors, version, None, None)
}

#[must_use]
pub fn resolve_library_dir(cli: &Cli) -> Option<PathBuf> {
    cli.library
        .as_deref()
        .map(|raw| bytes_to_path(raw).into_owned())
        .or_else(default_library_root)
}

fn run_statechart_cmd(cli: &Cli, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    let cli_owned = cli.clone();
    match run_on_source_stack(move || {
        let mut out_buf = Vec::new();
        let mut err_buf = Vec::new();
        let status = run_statechart_inner(&cli_owned, &mut out_buf, &mut err_buf);
        (status, out_buf, err_buf)
    }) {
        Ok((status, out_buf, err_buf)) => {
            if !out_buf.is_empty() {
                let _ = output.write_all(&out_buf);
                let _ = output.flush();
            }
            if !err_buf.is_empty() {
                let _ = errors.write_all(&err_buf);
                let _ = errors.flush();
            }
            status
        }
        Err(reason) => {
            let _ = writeln!(
                errors,
                "mo statechart: could not prepare pipeline stack: {reason}"
            );
            1
        }
    }
}

fn emit_statechart_diags(
    cli: &Cli,
    output: &mut dyn Write,
    errors: &mut dyn Write,
    sources: &SourceMap,
    diags: &mut DiagBag,
) -> i32 {
    if cli.json {
        let _ = write_version(output, Command::Statechart);
    }
    let _ = write_diagnostics(
        output,
        errors,
        cli.json,
        Command::Statechart,
        sources,
        diags,
        None,
    );
    1
}

fn emit_statechart_error(
    cli: &Cli,
    output: &mut dyn Write,
    errors: &mut dyn Write,
    msg: &str,
    code: i32,
) -> i32 {
    if cli.json {
        let _ = write_version(output, Command::Statechart);
        let line = mo_test::statechart::render_statechart_error_json(msg);
        let _ = output.write_all(line.as_bytes());
        let _ = output.flush();
    } else {
        let _ = writeln!(errors, "mo statechart: {msg}");
        let _ = errors.flush();
    }
    code
}

fn run_statechart_inner(cli: &Cli, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::default();
    let load_opts = load_options_for(cli);
    let entry = cli.file(0);
    let Some(modules) = load_program_bytes(&mut sources, entry, &load_opts, &mut diags) else {
        return emit_statechart_diags(cli, output, errors, &sources, &mut diags);
    };
    if diags.has_any() {
        return emit_statechart_diags(cli, output, errors, &sources, &mut diags);
    }
    let Some(mut program) = check_program(Some(&sources), modules, &mut diags) else {
        return emit_statechart_diags(cli, output, errors, &sources, &mut diags);
    };
    if diags.has_any() {
        return emit_statechart_diags(cli, output, errors, &sources, &mut diags);
    }

    let actor = match cli.actor.as_deref() {
        None => None,
        Some(raw) => match std::str::from_utf8(raw) {
            Ok(s) => Some(s),
            Err(_) => {
                return emit_statechart_error(
                    cli,
                    output,
                    errors,
                    "--actor must be valid UTF-8",
                    2,
                );
            }
        },
    };
    let view = match cli.view.as_deref() {
        None => None,
        Some(raw) => match std::str::from_utf8(raw) {
            Ok(s) => Some(s),
            Err(_) => {
                return emit_statechart_error(cli, output, errors, "--view must be valid UTF-8", 2);
            }
        },
    };

    let opts = mo_test::statechart::StatechartOptions {
        actor,
        view,
        max_states: cli.max_states.unwrap_or(MO_LIMIT_STATECHART_STATES as u32),
        max_depth: cli
            .statechart_max_depth
            .unwrap_or(MO_LIMIT_STATECHART_DEPTH as u32),
        limits: cli.limits,
    };

    let report = match mo_test::statechart::explore_statechart(&mut program, &sources, &opts) {
        Ok(r) => r,
        Err(msg) => return emit_statechart_error(cli, output, errors, &msg, 1),
    };

    if let Some(dest_raw) = cli.to_test_path.as_deref() {
        let dest = bytes_to_path(dest_raw);
        let entry_path = cli.file_path(0);
        if dest.as_ref() == entry_path.as_ref()
            || std::fs::canonicalize(dest.as_ref())
                .ok()
                .zip(std::fs::canonicalize(entry_path.as_ref()).ok())
                .is_some_and(|(a, b)| a == b)
        {
            return emit_statechart_error(
                cli,
                output,
                errors,
                "--to-test path cannot overwrite the input file",
                2,
            );
        }
        let actor_src = report
            .module_file
            .and_then(|fid| sources.get(fid))
            .map(|sf| String::from_utf8_lossy(sf.bytes()).into_owned())
            .or_else(|| std::fs::read_to_string(entry_path.as_ref()).ok());
        let Some(actor_src) = actor_src else {
            return emit_statechart_error(
                cli,
                output,
                errors,
                "could not read actor source for --to-test export",
                1,
            );
        };
        let test_src =
            mo_test::statechart::render_statechart_test(&actor_src, &report, Some(dest.as_ref()));
        if let Err(err) = std::fs::write(dest.as_ref(), test_src) {
            return emit_statechart_error(
                cli,
                output,
                errors,
                &format!("could not write {}: {err}", dest.display()),
                1,
            );
        }
    }

    if cli.json {
        if !write_version(output, Command::Statechart) {
            let _ = writeln!(errors, "mo: could not write version record");
            return 1;
        }
        let line = mo_test::statechart::render_statechart_json(&report);
        if output.write_all(line.as_bytes()).is_err() || output.flush().is_err() {
            return 1;
        }
    } else {
        let text = mo_test::statechart::render_statechart_text(&report);
        if output.write_all(text.as_bytes()).is_err() || output.flush().is_err() {
            return 1;
        }
    }

    if report.violation.is_some() && !cli.allow_violations {
        1
    } else {
        0
    }
}
