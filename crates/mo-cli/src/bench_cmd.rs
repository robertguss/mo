use std::fmt::Write as _;
use std::hint::black_box;
use std::io::Write;
use std::time::Instant;

use mo_base::{DiagBag, SourceMap};
use mo_bytecode::{BytecodeFile, FunctionKind, TypeKind, load as load_bytecode};
use mo_check::{
    LibraryMode, LoadOptions, check_program, default_embedded_library, default_library_root,
    load_program_bytes,
};
use mo_codegen::compile_services;
use mo_core::check_program_services;
use mo_def::limits::{
    MO_CLI_CHECK_SIZE, MO_LIMIT_BENCH_MAX_TRIALS, MO_LIMIT_BENCH_MIN_TRIALS, MO_LIMIT_BENCH_WARMUP,
};
use mo_heap::Value;
use mo_heap::print::value_print_bounded;
use mo_heap::saved::encode_value;
use mo_host::HostContext;
use mo_lower::lower_services;
use mo_vm::{Image, Limits, Outcome, Process};

use crate::cli::{Cli, Command};
use crate::execute::run_on_source_stack;
use crate::fs_util::bytes_to_path;
use crate::render::{write_diagnostics, write_version};

const DEFAULT_BENCH_TRIALS: u32 = 11;

struct CompiledBenchFile {
    image: Image,
    entry_module: String,
}

#[derive(Debug, Clone)]
struct BenchCounters {
    vm_instructions: u64,
    heap_allocs: u64,
    heap_peak_bytes: usize,
    rc_reuse_hits: u64,
    rc_reuse_misses: u64,
}

#[derive(Debug, Clone)]
struct BenchStats {
    name: String,
    trials: u32,
    min_ns: u64,
    median_ns: u64,
    max_ns: u64,
    counters: BenchCounters,
    output_preview: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompareVerdict {
    Faster,
    Slower,
    Inconclusive,
}

impl CompareVerdict {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Faster => "faster",
            Self::Slower => "slower",
            Self::Inconclusive => "inconclusive",
        }
    }

    const fn text_label(self) -> &'static str {
        match self {
            Self::Faster => "faster (non-overlapping ranges)",
            Self::Slower => "slower (non-overlapping ranges)",
            Self::Inconclusive => "inconclusive (overlapping ranges)",
        }
    }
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

fn compile_bench_file(
    cli: &Cli,
    file_bytes: &[u8],
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> Result<CompiledBenchFile, i32> {
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let load_opts = load_options_for(cli);
    let Some(modules) = load_program_bytes(&mut sources, file_bytes, &load_opts, &mut diags) else {
        let _ = write_diagnostics(
            output,
            errors,
            cli.json,
            Command::Bench,
            &sources,
            &mut diags,
            None,
        );
        return Err(1);
    };
    if diags.has_any() {
        let _ = write_diagnostics(
            output,
            errors,
            cli.json,
            Command::Bench,
            &sources,
            &mut diags,
            None,
        );
        return Err(1);
    }
    let entry_module = modules.modules[0].name.clone();
    let Some(program) = check_program(Some(&sources), modules, &mut diags) else {
        let _ = write_diagnostics(
            output,
            errors,
            cli.json,
            Command::Bench,
            &sources,
            &mut diags,
            None,
        );
        return Err(1);
    };
    if diags.has_any() {
        let _ = write_diagnostics(
            output,
            errors,
            cli.json,
            Command::Bench,
            &sources,
            &mut diags,
            None,
        );
        return Err(1);
    }
    let Some(lowered) = lower_services(&program, Some(&sources), &mut diags) else {
        let _ = write_diagnostics(
            output,
            errors,
            cli.json,
            Command::Bench,
            &sources,
            &mut diags,
            None,
        );
        return Err(1);
    };
    if diags.has_any() {
        let _ = write_diagnostics(
            output,
            errors,
            cli.json,
            Command::Bench,
            &sources,
            &mut diags,
            None,
        );
        return Err(1);
    }
    let svcs = (!lowered.services.items.is_empty()).then_some(&lowered.services);
    if !check_program_services(&lowered.arena, &lowered.program, svcs, &mut diags)
        || diags.has_any()
    {
        let _ = write_diagnostics(
            output,
            errors,
            cli.json,
            Command::Bench,
            &sources,
            &mut diags,
            None,
        );
        return Err(1);
    }
    let Some(wire) = compile_services(&lowered.arena, &lowered.program, svcs, &mut diags) else {
        let _ = write_diagnostics(
            output,
            errors,
            cli.json,
            Command::Bench,
            &sources,
            &mut diags,
            None,
        );
        return Err(1);
    };
    let bc = match load_bytecode(&wire) {
        Ok(b) => b,
        Err(err) => {
            let _ = writeln!(errors, "mo bench: failed to load bytecode: {err}");
            return Err(1);
        }
    };
    let image = match Image::init(bc, cli.limits) {
        Ok(img) => img,
        Err(boxed) => {
            let _ = writeln!(
                errors,
                "mo bench: initialization failed: {}",
                boxed.1.reason
            );
            return Err(1);
        }
    };
    Ok(CompiledBenchFile {
        image,
        entry_module,
    })
}

fn validate_bench_fn(file: &BytecodeFile, fn_idx: u32, label: &str) -> Result<(), String> {
    let f = &file.functions[fn_idx as usize];
    if !f.parameters.is_empty() {
        return Err(format!(
            "benchmark `{label}` must take 0 parameters (found {})",
            f.parameters.len()
        ));
    }
    let ret_kind = file.types.get(f.result_type).kind;
    if ret_kind == TypeKind::Unit {
        return Err(format!(
            "benchmark `{label}` returns Unit; benchmarks must return a computed non-Unit value"
        ));
    }
    Ok(())
}

fn discover_bench_functions(compiled: &CompiledBenchFile) -> Result<Vec<(String, u32)>, String> {
    let file = compiled.image.file();
    let prefix = format!("{}.bench_", compiled.entry_module);
    let mut found = Vec::new();
    for (idx, f) in file.functions.iter().enumerate() {
        if f.kind != FunctionKind::Function {
            continue;
        }
        let full = file.string(f.name);
        if let Some(short) = full.strip_prefix(&prefix) {
            let bench_name = format!("bench_{short}");
            validate_bench_fn(file, idx as u32, &bench_name)?;
            found.push((bench_name, idx as u32));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    if found.is_empty() {
        return Err(format!(
            "no `fn bench_*() : T` functions found in module {}",
            compiled.entry_module
        ));
    }
    Ok(found)
}

fn resolve_named_fn(compiled: &CompiledBenchFile, name: &str) -> Result<(String, u32), String> {
    let file = compiled.image.file();
    let want_qualified = if name.contains('.') {
        name.to_string()
    } else {
        format!("{}.{name}", compiled.entry_module)
    };
    for (idx, f) in file.functions.iter().enumerate() {
        if f.kind != FunctionKind::Function {
            continue;
        }
        if file.string(f.name) == want_qualified {
            validate_bench_fn(file, idx as u32, name)?;
            return Ok((name.to_string(), idx as u32));
        }
    }
    Err(format!(
        "benchmark function `{name}` not found (looked for `{want_qualified}`)"
    ))
}

fn is_result_error(file: &BytecodeFile, ty: u32, val: &Value) -> bool {
    let td = file.types.get(ty);
    td.kind == TypeKind::Choice
        && td.cases.len() == 2
        && td.cases[0].name == "Ok"
        && td.cases[1].name == "Error"
        && val.as_tag() == 1
}

fn check_return_value(
    file: &BytecodeFile,
    fn_idx: u32,
    label: &str,
    val: &Value,
) -> Result<(Vec<u8>, String), String> {
    let ret_ty = file.functions[fn_idx as usize].result_type;
    let _ = black_box(val);
    if is_result_error(file, ret_ty, val) {
        let shown = value_print_bounded(&file.types, ret_ty, val, true, 128)
            .unwrap_or_else(|| "Error(...)".to_string());
        return Err(format!("benchmark `{label}` returned an error: {shown}"));
    }
    let mut encoded = Vec::new();
    encode_value(&file.types, ret_ty, val, &mut encoded).map_err(|e| {
        format!(
            "benchmark `{label}` result could not be encoded: {}",
            e.refusal_message()
        )
    })?;
    let preview = value_print_bounded(&file.types, ret_ty, val, true, 80)
        .unwrap_or_else(|| "<value>".to_string());
    Ok((encoded, preview))
}

fn run_counted_pass(
    image: &Image,
    limits: Limits,
    fn_idx: u32,
    label: &str,
) -> Result<(BenchCounters, Vec<u8>, String), String> {
    let mut proc = Process::new(image, limits, HostContext::stdio(Vec::new(), Vec::new()));
    let (outcome, steps) = proc.call_with_budget(fn_idx, Vec::new(), u64::MAX / 2);
    let val = match outcome {
        Outcome::Returned(v) => v,
        Outcome::Failed(d) | Outcome::Stopped(d) => {
            return Err(format!("benchmark `{label}` failed: {}", d.reason));
        }
    };
    if steps == 0 {
        return Err(format!(
            "benchmark `{label}` executed 0 VM instructions (dead or empty)"
        ));
    }
    let (encoded, preview) = check_return_value(image.file(), fn_idx, label, &val)?;
    let counters = BenchCounters {
        vm_instructions: steps,
        heap_allocs: proc.heap().alloc_count(),
        heap_peak_bytes: proc.memory_peak(),
        rc_reuse_hits: proc.heap().reuse_hits(),
        rc_reuse_misses: proc.heap().reuse_misses(),
    };
    Ok((counters, encoded, preview))
}

fn run_timed_trial(
    image: &Image,
    limits: Limits,
    fn_idx: u32,
    label: &str,
) -> Result<(u64, Vec<u8>), String> {
    let mut proc = Process::new(image, limits, HostContext::stdio(Vec::new(), Vec::new()));
    let start = Instant::now();
    let outcome = proc.call(fn_idx, Vec::new());
    let elapsed_ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
    let val = match outcome {
        Outcome::Returned(v) => v,
        Outcome::Failed(d) | Outcome::Stopped(d) => {
            return Err(format!("benchmark `{label}` failed: {}", d.reason));
        }
    };
    let (encoded, _) = check_return_value(image.file(), fn_idx, label, &val)?;
    Ok((elapsed_ns, encoded))
}

fn summarize_timings(
    name: String,
    mut samples_ns: Vec<u64>,
    counters: BenchCounters,
    output_preview: String,
) -> BenchStats {
    samples_ns.sort_unstable();
    let trials = samples_ns.len() as u32;
    let min_ns = samples_ns.first().copied().unwrap_or(0);
    let max_ns = samples_ns.last().copied().unwrap_or(0);
    let mid = samples_ns.len() / 2;
    let median_ns = if samples_ns.is_empty() {
        0
    } else if samples_ns.len() % 2 == 1 {
        samples_ns[mid]
    } else {
        samples_ns[mid - 1].saturating_add(samples_ns[mid]) / 2
    };
    BenchStats {
        name,
        trials,
        min_ns,
        median_ns,
        max_ns,
        counters,
        output_preview,
    }
}

fn compare_verdict(a: &BenchStats, b: &BenchStats) -> CompareVerdict {
    if b.max_ns < a.min_ns {
        CompareVerdict::Faster
    } else if a.max_ns < b.min_ns {
        CompareVerdict::Slower
    } else {
        CompareVerdict::Inconclusive
    }
}

fn bench_single(
    compiled: &CompiledBenchFile,
    fn_idx: u32,
    name: &str,
    trials: u32,
    warmup: u32,
    limits: Limits,
) -> Result<BenchStats, String> {
    let (counters, expected_bytes, preview) =
        run_counted_pass(&compiled.image, limits, fn_idx, name)?;
    for _ in 0..warmup {
        let (_, bytes) = run_timed_trial(&compiled.image, limits, fn_idx, name)?;
        if bytes != expected_bytes {
            return Err(format!(
                "benchmark `{name}` produced non-deterministic output"
            ));
        }
    }
    let mut samples = Vec::with_capacity(trials as usize);
    for _ in 0..trials {
        let (ns, bytes) = run_timed_trial(&compiled.image, limits, fn_idx, name)?;
        if bytes != expected_bytes {
            return Err(format!(
                "benchmark `{name}` produced non-deterministic output"
            ));
        }
        samples.push(ns);
    }
    Ok(summarize_timings(
        name.to_string(),
        samples,
        counters,
        preview,
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "A/B alternating benchmark needs both compiled images, function ids, labels, trial counts, and limits"
)]
fn bench_ab_pair(
    comp_a: &CompiledBenchFile,
    fn_a: u32,
    name_a: &str,
    comp_b: &CompiledBenchFile,
    fn_b: u32,
    name_b: &str,
    trials: u32,
    warmup: u32,
    limits: Limits,
) -> Result<(BenchStats, BenchStats, CompareVerdict), String> {
    let (counters_a, bytes_a0, preview_a) = run_counted_pass(&comp_a.image, limits, fn_a, name_a)?;
    let (counters_b, bytes_b0, preview_b) = run_counted_pass(&comp_b.image, limits, fn_b, name_b)?;
    if bytes_a0 != bytes_b0 {
        return Err(format!(
            "A/B output mismatch: `{name_a}` returned {preview_a} while `{name_b}` returned {preview_b}"
        ));
    }

    for _ in 0..warmup {
        let (_, ba) = run_timed_trial(&comp_a.image, limits, fn_a, name_a)?;
        let (_, bb) = run_timed_trial(&comp_b.image, limits, fn_b, name_b)?;
        if ba != bb || ba != bytes_a0 {
            return Err(format!(
                "A/B output mismatch during warmup between `{name_a}` and `{name_b}`"
            ));
        }
    }

    let mut samples_a = Vec::with_capacity(trials as usize);
    let mut samples_b = Vec::with_capacity(trials as usize);
    for t in 0..trials {
        let (ns_a, ba, ns_b, bb) = if t % 2 == 0 {
            let (na, ba) = run_timed_trial(&comp_a.image, limits, fn_a, name_a)?;
            let (nb, bb) = run_timed_trial(&comp_b.image, limits, fn_b, name_b)?;
            (na, ba, nb, bb)
        } else {
            let (nb, bb) = run_timed_trial(&comp_b.image, limits, fn_b, name_b)?;
            let (na, ba) = run_timed_trial(&comp_a.image, limits, fn_a, name_a)?;
            (na, ba, nb, bb)
        };
        if ba != bb || ba != bytes_a0 {
            return Err(format!(
                "A/B output mismatch on trial {} between `{name_a}` and `{name_b}`",
                t + 1
            ));
        }
        samples_a.push(ns_a);
        samples_b.push(ns_b);
    }

    let stats_a = summarize_timings(name_a.to_string(), samples_a, counters_a, preview_a);
    let stats_b = summarize_timings(name_b.to_string(), samples_b, counters_b, preview_b);
    let verdict = compare_verdict(&stats_a, &stats_b);
    Ok((stats_a, stats_b, verdict))
}

fn fmt_duration_ns(ns: u64) -> String {
    if ns >= 1_000_000_000 {
        format!("{:.3}s", (ns as f64) / 1e9)
    } else if ns >= 1_000_000 {
        format!("{:.3}ms", (ns as f64) / 1e6)
    } else if ns >= 1_000 {
        format!("{:.2}us", (ns as f64) / 1e3)
    } else {
        format!("{ns}ns")
    }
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

fn push_stats_json(out: &mut String, s: &BenchStats) {
    out.push_str("{\"name\":");
    push_json_str(out, &s.name);
    let _ = write!(
        out,
        ",\"trials\":{},\"min_ns\":{},\"median_ns\":{},\"max_ns\":{},\"vm_instructions\":{},\"heap_allocs\":{},\"heap_peak_bytes\":{},\"rc_reuse_hits\":{},\"rc_reuse_misses\":{},\"output\":",
        s.trials,
        s.min_ns,
        s.median_ns,
        s.max_ns,
        s.counters.vm_instructions,
        s.counters.heap_allocs,
        s.counters.heap_peak_bytes,
        s.counters.rc_reuse_hits,
        s.counters.rc_reuse_misses
    );
    push_json_str(out, &s.output_preview);
    out.push('}');
}

fn write_single_stats(out: &mut String, s: &BenchStats, json: bool) {
    if json {
        out.push_str("{\"record\":\"bench\",\"mode\":\"single\",\"result\":");
        push_stats_json(out, s);
        out.push_str("}\n");
    } else {
        let _ = writeln!(
            out,
            "{}: median {} [{} .. {}] ({} trials) | vm_instructions={} heap_allocs={} heap_peak_bytes={} rc_reuse_hits={} rc_reuse_misses={}",
            s.name,
            fmt_duration_ns(s.median_ns),
            fmt_duration_ns(s.min_ns),
            fmt_duration_ns(s.max_ns),
            s.trials,
            s.counters.vm_instructions,
            s.counters.heap_allocs,
            s.counters.heap_peak_bytes,
            s.counters.rc_reuse_hits,
            s.counters.rc_reuse_misses,
        );
    }
}

fn write_ab_stats(
    out: &mut String,
    a: &BenchStats,
    b: &BenchStats,
    verdict: CompareVerdict,
    json: bool,
) {
    if json {
        out.push_str("{\"record\":\"bench\",\"mode\":\"compare\",\"verdict\":");
        push_json_str(out, verdict.as_str());
        out.push_str(",\"a\":");
        push_stats_json(out, a);
        out.push_str(",\"b\":");
        push_stats_json(out, b);
        out.push_str("}\n");
    } else {
        let _ = writeln!(
            out,
            "A ({}): median {} [{} .. {}] | vm_instructions={} heap_allocs={} heap_peak_bytes={} rc_reuse_hits={} rc_reuse_misses={}",
            a.name,
            fmt_duration_ns(a.median_ns),
            fmt_duration_ns(a.min_ns),
            fmt_duration_ns(a.max_ns),
            a.counters.vm_instructions,
            a.counters.heap_allocs,
            a.counters.heap_peak_bytes,
            a.counters.rc_reuse_hits,
            a.counters.rc_reuse_misses,
        );
        let _ = writeln!(
            out,
            "B ({}): median {} [{} .. {}] | vm_instructions={} heap_allocs={} heap_peak_bytes={} rc_reuse_hits={} rc_reuse_misses={}",
            b.name,
            fmt_duration_ns(b.median_ns),
            fmt_duration_ns(b.min_ns),
            fmt_duration_ns(b.max_ns),
            b.counters.vm_instructions,
            b.counters.heap_allocs,
            b.counters.heap_peak_bytes,
            b.counters.rc_reuse_hits,
            b.counters.rc_reuse_misses,
        );
        let _ = writeln!(out, "verdict: {}", verdict.text_label());
    }
}

pub fn run_bench(cli: &Cli, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    #[cfg(debug_assertions)]
    if !cli.allow_debug {
        let _ = writeln!(
            errors,
            "mo bench refuses to run in debug builds; build release binary (`cargo build --release --bin mo`)"
        );
        let _ = errors.flush();
        return 2;
    }

    let trials = cli.trials.unwrap_or(DEFAULT_BENCH_TRIALS);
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
    let warmup = cli.warmup.unwrap_or(MO_LIMIT_BENCH_WARMUP as u32);

    let cli_owned = cli.clone();
    match run_on_source_stack(move || {
        let mut out_buf = Vec::new();
        let mut err_buf = Vec::new();
        let status = run_bench_inner(&cli_owned, trials, warmup, &mut out_buf, &mut err_buf);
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

fn run_bench_inner(
    cli: &Cli,
    trials: u32,
    warmup: u32,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    let comp_a = match compile_bench_file(cli, cli.file(0), output, errors) {
        Ok(c) => c,
        Err(rc) => return rc,
    };

    let mut rendered = String::new();
    if let Some(cmp_raw) = cli.compare.as_deref() {
        let Ok(cmp_str) = std::str::from_utf8(cmp_raw) else {
            let _ = writeln!(errors, "mo bench: --compare must be valid UTF-8");
            return 2;
        };
        let Some((name_a, name_b)) = cmp_str.split_once(':') else {
            let _ = writeln!(errors, "mo bench: --compare expects fn_a:fn_b");
            return 2;
        };
        if name_a.is_empty() || name_b.is_empty() {
            let _ = writeln!(errors, "mo bench: --compare expects nonempty fn_a:fn_b");
            return 2;
        }
        let comp_b_opt = if cli.files.len() == 2 {
            match compile_bench_file(cli, cli.file(1), output, errors) {
                Ok(c) => Some(c),
                Err(rc) => return rc,
            }
        } else {
            None
        };
        let comp_b = comp_b_opt.as_ref().unwrap_or(&comp_a);
        let (label_a, fn_a) = match resolve_named_fn(&comp_a, name_a) {
            Ok(v) => v,
            Err(msg) => {
                let _ = writeln!(errors, "mo bench: {msg}");
                return 1;
            }
        };
        let (label_b, fn_b) = match resolve_named_fn(comp_b, name_b) {
            Ok(v) => v,
            Err(msg) => {
                let _ = writeln!(errors, "mo bench: {msg}");
                return 1;
            }
        };
        match bench_ab_pair(
            &comp_a, fn_a, &label_a, comp_b, fn_b, &label_b, trials, warmup, cli.limits,
        ) {
            Ok((sa, sb, verdict)) => write_ab_stats(&mut rendered, &sa, &sb, verdict, cli.json),
            Err(msg) => {
                let _ = writeln!(errors, "mo bench: {msg}");
                return 1;
            }
        }
    } else if cli.files.len() == 2 {
        let comp_b = match compile_bench_file(cli, cli.file(1), output, errors) {
            Ok(c) => c,
            Err(rc) => return rc,
        };
        let list_a = match discover_bench_functions(&comp_a) {
            Ok(v) => v,
            Err(msg) => {
                let _ = writeln!(errors, "mo bench: {msg}");
                return 1;
            }
        };
        let list_b = match discover_bench_functions(&comp_b) {
            Ok(v) => v,
            Err(msg) => {
                let _ = writeln!(errors, "mo bench: {msg}");
                return 1;
            }
        };
        let mut matched_any = false;
        for (name_a, fn_a) in &list_a {
            let Some((_, fn_b)) = list_b.iter().find(|(nb, _)| nb == name_a) else {
                continue;
            };
            matched_any = true;
            match bench_ab_pair(
                &comp_a, *fn_a, name_a, &comp_b, *fn_b, name_a, trials, warmup, cli.limits,
            ) {
                Ok((sa, sb, verdict)) => write_ab_stats(&mut rendered, &sa, &sb, verdict, cli.json),
                Err(msg) => {
                    let _ = writeln!(errors, "mo bench: {msg}");
                    return 1;
                }
            }
        }
        if !matched_any {
            let _ = writeln!(
                errors,
                "mo bench: no matching `bench_*` functions shared between the two files"
            );
            return 1;
        }
    } else {
        let list = match discover_bench_functions(&comp_a) {
            Ok(v) => v,
            Err(msg) => {
                let _ = writeln!(errors, "mo bench: {msg}");
                return 1;
            }
        };
        for (name, fn_idx) in &list {
            match bench_single(&comp_a, *fn_idx, name, trials, warmup, cli.limits) {
                Ok(stats) => write_single_stats(&mut rendered, &stats, cli.json),
                Err(msg) => {
                    let _ = writeln!(errors, "mo bench: {msg}");
                    return 1;
                }
            }
        }
    }

    if cli.json && !write_version(output, Command::Bench) {
        let _ = writeln!(errors, "mo: could not write version record");
        return 1;
    }
    if output.write_all(rendered.as_bytes()).is_err() || output.flush().is_err() {
        return 1;
    }
    0
}
