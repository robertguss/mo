mod render;
mod run;

use std::collections::BTreeSet;
use std::io::Write;

use mo_base::{DiagBag, SourceMap};
use mo_bytecode::load as load_bytecode;
use mo_check::{
    LibraryMode, LoadOptions, ModuleId, check_program, default_embedded_library,
    default_library_root, load_program_bytes,
};
use mo_codegen::compile_verified_services;
use mo_core::verify_program_services;
use mo_def::limits::{
    MO_CLI_CHECK_SIZE, MO_LIMIT_BENCH_MAX_TRIALS, MO_LIMIT_BENCH_MIN_TRIALS, MO_LIMIT_BENCH_WARMUP,
};
use mo_lower::lower_services;
use mo_vm::Image;

use crate::cli::{Cli, Command};
use crate::execute::run_on_source_stack;
use crate::fs_util::bytes_to_path;
use crate::render::{write_diagnostics, write_version};

use self::render::{write_ab_stats, write_bench_error_json, write_single_stats};
use self::run::{
    BenchRunConfig, BenchTarget, CompiledBenchFile, bench_ab_pair, bench_single,
    discover_bench_functions, resolve_named_fn,
};

const DEFAULT_BENCH_TRIALS: u32 = 11;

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

fn emit_bench_error(
    cli: &Cli,
    version_written: &mut bool,
    output: &mut dyn Write,
    errors: &mut dyn Write,
    msg: &str,
) {
    if cli.json {
        if !*version_written && write_version(output, Command::Bench) {
            *version_written = true;
        }
        let line = write_bench_error_json(msg);
        let _ = output.write_all(line.as_bytes());
        let _ = output.flush();
    } else {
        let _ = writeln!(errors, "mo bench: {msg}");
        let _ = errors.flush();
    }
}

fn emit_compile_diags(
    cli: &Cli,
    version_written: &mut bool,
    output: &mut dyn Write,
    errors: &mut dyn Write,
    sources: &SourceMap,
    diags: &mut DiagBag,
) -> i32 {
    if cli.json && !*version_written && write_version(output, Command::Bench) {
        *version_written = true;
    }
    let _ = write_diagnostics(
        output,
        errors,
        cli.json,
        Command::Bench,
        sources,
        diags,
        None,
    );
    1
}

fn compile_bench_file(
    cli: &Cli,
    file_bytes: &[u8],
    version_written: &mut bool,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> Result<CompiledBenchFile, i32> {
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let load_opts = load_options_for(cli);
    let Some(modules) = load_program_bytes(&mut sources, file_bytes, &load_opts, &mut diags) else {
        return Err(emit_compile_diags(
            cli,
            version_written,
            output,
            errors,
            &sources,
            &mut diags,
        ));
    };
    if diags.has_any() {
        return Err(emit_compile_diags(
            cli,
            version_written,
            output,
            errors,
            &sources,
            &mut diags,
        ));
    }
    let entry_module = modules.modules[0].name.clone();
    let Some(program) = check_program(Some(&sources), modules, &mut diags) else {
        return Err(emit_compile_diags(
            cli,
            version_written,
            output,
            errors,
            &sources,
            &mut diags,
        ));
    };
    if diags.has_any() {
        return Err(emit_compile_diags(
            cli,
            version_written,
            output,
            errors,
            &sources,
            &mut diags,
        ));
    }

    let mut entry_free_fns = BTreeSet::new();
    let mut generic_entry_fns = BTreeSet::new();
    for func in &program.functions {
        if func.symbol.module != ModuleId(0) {
            continue;
        }
        let sym = program.interfaces.symbol(func.symbol);
        if sym.receiver.is_some() {
            continue;
        }
        let sig = &program.signatures.functions[func.signature.index()];
        if !sig.type_parameters.is_empty() {
            generic_entry_fns.insert(sym.name.clone());
        } else {
            entry_free_fns.insert(sym.name.clone());
        }
    }

    let Some(lowered) = lower_services(&program, Some(&sources), &mut diags) else {
        return Err(emit_compile_diags(
            cli,
            version_written,
            output,
            errors,
            &sources,
            &mut diags,
        ));
    };
    if diags.has_any() {
        return Err(emit_compile_diags(
            cli,
            version_written,
            output,
            errors,
            &sources,
            &mut diags,
        ));
    }
    let svcs = (!lowered.services.items.is_empty()).then_some(&lowered.services);
    let Some(verified) =
        verify_program_services(&lowered.arena, &lowered.program, svcs, &mut diags)
    else {
        return Err(emit_compile_diags(
            cli,
            version_written,
            output,
            errors,
            &sources,
            &mut diags,
        ));
    };
    if diags.has_any() {
        return Err(emit_compile_diags(
            cli,
            version_written,
            output,
            errors,
            &sources,
            &mut diags,
        ));
    }
    let Some(wire) = compile_verified_services(verified, &mut diags) else {
        return Err(emit_compile_diags(
            cli,
            version_written,
            output,
            errors,
            &sources,
            &mut diags,
        ));
    };
    let bc = match load_bytecode(&wire) {
        Ok(b) => b,
        Err(err) => {
            emit_bench_error(
                cli,
                version_written,
                output,
                errors,
                &format!("failed to load bytecode: {err}"),
            );
            return Err(1);
        }
    };
    let mut image = match Image::init(bc, cli.limits) {
        Ok(img) => img,
        Err(boxed) => {
            emit_bench_error(
                cli,
                version_written,
                output,
                errors,
                &format!("initialization failed: {}", boxed.1.reason),
            );
            return Err(1);
        }
    };
    if let Err(error) = image.set_engine(cli.engine) {
        emit_bench_error(cli, version_written, output, errors, &error.to_string());
        return Err(1);
    }
    Ok(CompiledBenchFile {
        image,
        entry_module,
        entry_free_fns,
        generic_entry_fns,
    })
}

fn parse_compare_flag(cli: &Cli) -> Result<Option<(String, String)>, String> {
    let Some(cmp_raw) = cli.bench.compare.as_deref() else {
        return Ok(None);
    };
    let Ok(cmp_str) = std::str::from_utf8(cmp_raw) else {
        return Err("--compare must be valid UTF-8".to_string());
    };
    let Some((name_a, name_b)) = cmp_str.split_once(':') else {
        return Err("--compare expects fn_a:fn_b".to_string());
    };
    if name_a.is_empty() || name_b.is_empty() || name_b.contains(':') {
        return Err("--compare expects nonempty fn_a:fn_b".to_string());
    }
    Ok(Some((name_a.to_string(), name_b.to_string())))
}

pub fn run_bench(cli: &Cli, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    #[cfg(debug_assertions)]
    if !cli.bench.allow_debug {
        let _ = writeln!(
            errors,
            "mo bench refuses to run in debug builds; build release binary (`cargo build --release --bin mo`)"
        );
        let _ = errors.flush();
        return 2;
    }

    let trials = cli.bench.trials.unwrap_or(DEFAULT_BENCH_TRIALS);
    if u64::from(trials) < MO_LIMIT_BENCH_MIN_TRIALS
        || u64::from(trials) > MO_LIMIT_BENCH_MAX_TRIALS
    {
        let _ = writeln!(
            errors,
            "mo bench: --trials must be between {MO_LIMIT_BENCH_MIN_TRIALS} and {MO_LIMIT_BENCH_MAX_TRIALS}"
        );
        let _ = errors.flush();
        return 2;
    }
    let warmup = cli.bench.warmup.unwrap_or(MO_LIMIT_BENCH_WARMUP as u32);
    if u64::from(warmup) > MO_LIMIT_BENCH_MAX_TRIALS {
        let _ = writeln!(
            errors,
            "mo bench: --warmup must be at most {MO_LIMIT_BENCH_MAX_TRIALS}"
        );
        let _ = errors.flush();
        return 2;
    }
    let compare_pair = match parse_compare_flag(cli) {
        Ok(pair) => pair,
        Err(msg) => {
            let _ = writeln!(errors, "mo bench: {msg}");
            let _ = errors.flush();
            return 2;
        }
    };

    let cfg = BenchRunConfig {
        trials,
        warmup,
        limits: cli.limits,
    };
    let cli_owned = cli.clone();
    match run_on_source_stack(move || {
        let mut out_buf = Vec::new();
        let mut err_buf = Vec::new();
        let status = run_bench_inner(
            &cli_owned,
            compare_pair.as_ref(),
            cfg,
            &mut out_buf,
            &mut err_buf,
        );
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
                "mo bench: could not prepare pipeline stack: {reason}"
            );
            1
        }
    }
}

fn run_compare_mode(
    cli: &Cli,
    comp_a: &CompiledBenchFile,
    pair: (&str, &str),
    cfg: BenchRunConfig,
    version_written: &mut bool,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> Result<String, i32> {
    let (name_a, name_b) = pair;
    let comp_b_opt = if cli.files.len() == 2 {
        Some(compile_bench_file(
            cli,
            cli.file(1),
            version_written,
            output,
            errors,
        )?)
    } else {
        None
    };
    let comp_b = comp_b_opt.as_ref().unwrap_or(comp_a);
    let (label_a, fn_a) = match resolve_named_fn(comp_a, name_a) {
        Ok(v) => v,
        Err(msg) => {
            emit_bench_error(cli, version_written, output, errors, &msg);
            return Err(1);
        }
    };
    let (label_b, fn_b) = match resolve_named_fn(comp_b, name_b) {
        Ok(v) => v,
        Err(msg) => {
            emit_bench_error(cli, version_written, output, errors, &msg);
            return Err(1);
        }
    };
    let target_a = BenchTarget {
        compiled: comp_a,
        fn_idx: fn_a,
        label: &label_a,
    };
    let target_b = BenchTarget {
        compiled: comp_b,
        fn_idx: fn_b,
        label: &label_b,
    };
    match bench_ab_pair(&target_a, &target_b, cfg) {
        Ok((sa, sb, verdict)) => {
            let mut rendered = String::new();
            write_ab_stats(
                &mut rendered,
                &sa,
                &sb,
                verdict,
                cli.json,
                cfg!(debug_assertions),
            );
            Ok(rendered)
        }
        Err(msg) => {
            emit_bench_error(cli, version_written, output, errors, &msg);
            Err(1)
        }
    }
}

fn run_two_file_mode(
    cli: &Cli,
    comp_a: &CompiledBenchFile,
    cfg: BenchRunConfig,
    version_written: &mut bool,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> Result<String, i32> {
    let comp_b = compile_bench_file(cli, cli.file(1), version_written, output, errors)?;
    let list_a = match discover_bench_functions(comp_a) {
        Ok(v) => v,
        Err(msg) => {
            emit_bench_error(cli, version_written, output, errors, &msg);
            return Err(1);
        }
    };
    let list_b = match discover_bench_functions(&comp_b) {
        Ok(v) => v,
        Err(msg) => {
            emit_bench_error(cli, version_written, output, errors, &msg);
            return Err(1);
        }
    };

    let names_a: BTreeSet<&str> = list_a.iter().map(|(n, _)| n.as_str()).collect();
    let names_b: BTreeSet<&str> = list_b.iter().map(|(n, _)| n.as_str()).collect();
    if names_a != names_b {
        let only_a: Vec<&str> = names_a.difference(&names_b).copied().collect();
        let only_b: Vec<&str> = names_b.difference(&names_a).copied().collect();
        let mut msg = String::from("benchmark sets differ between the two files");
        if !only_a.is_empty() {
            msg.push_str(&format!("; only in first: {}", only_a.join(", ")));
        }
        if !only_b.is_empty() {
            msg.push_str(&format!("; only in second: {}", only_b.join(", ")));
        }
        emit_bench_error(cli, version_written, output, errors, &msg);
        return Err(1);
    }

    let mut rendered = String::new();
    for (name_a, fn_a) in &list_a {
        let Some((_, fn_b)) = list_b.iter().find(|(nb, _)| nb == name_a) else {
            continue;
        };
        let target_a = BenchTarget {
            compiled: comp_a,
            fn_idx: *fn_a,
            label: name_a,
        };
        let target_b = BenchTarget {
            compiled: &comp_b,
            fn_idx: *fn_b,
            label: name_a,
        };
        match bench_ab_pair(&target_a, &target_b, cfg) {
            Ok((sa, sb, verdict)) => write_ab_stats(
                &mut rendered,
                &sa,
                &sb,
                verdict,
                cli.json,
                cfg!(debug_assertions),
            ),
            Err(msg) => {
                emit_bench_error(cli, version_written, output, errors, &msg);
                return Err(1);
            }
        }
    }
    Ok(rendered)
}

fn run_single_file_mode(
    cli: &Cli,
    comp_a: &CompiledBenchFile,
    cfg: BenchRunConfig,
    version_written: &mut bool,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> Result<String, i32> {
    let list = match discover_bench_functions(comp_a) {
        Ok(v) => v,
        Err(msg) => {
            emit_bench_error(cli, version_written, output, errors, &msg);
            return Err(1);
        }
    };
    let mut rendered = String::new();
    for (name, fn_idx) in &list {
        let target = BenchTarget {
            compiled: comp_a,
            fn_idx: *fn_idx,
            label: name,
        };
        match bench_single(&target, cfg) {
            Ok(stats) => {
                write_single_stats(&mut rendered, &stats, cli.json, cfg!(debug_assertions))
            }
            Err(msg) => {
                emit_bench_error(cli, version_written, output, errors, &msg);
                return Err(1);
            }
        }
    }
    Ok(rendered)
}

fn run_bench_inner(
    cli: &Cli,
    compare_pair: Option<&(String, String)>,
    cfg: BenchRunConfig,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    let mut version_written = false;
    let comp_a = match compile_bench_file(cli, cli.file(0), &mut version_written, output, errors) {
        Ok(c) => c,
        Err(rc) => return rc,
    };

    let rendered = if let Some((name_a, name_b)) = compare_pair {
        match run_compare_mode(
            cli,
            &comp_a,
            (name_a, name_b),
            cfg,
            &mut version_written,
            output,
            errors,
        ) {
            Ok(r) => r,
            Err(rc) => return rc,
        }
    } else if cli.files.len() == 2 {
        match run_two_file_mode(cli, &comp_a, cfg, &mut version_written, output, errors) {
            Ok(r) => r,
            Err(rc) => return rc,
        }
    } else {
        match run_single_file_mode(cli, &comp_a, cfg, &mut version_written, output, errors) {
            Ok(r) => r,
            Err(rc) => return rc,
        }
    };

    if cli.json && !version_written && !write_version(output, Command::Bench) {
        let _ = writeln!(errors, "mo: could not write version record");
        return 1;
    }
    if output.write_all(rendered.as_bytes()).is_err() || output.flush().is_err() {
        return 1;
    }
    0
}
