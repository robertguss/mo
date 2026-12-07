use std::collections::BTreeSet;
use std::hint::black_box;
use std::time::Instant;

use mo_bytecode::{BytecodeFile, FunctionKind, TypeKind};
use mo_heap::Value;
use mo_heap::print::value_print_bounded;
use mo_heap::saved::{CanonicalEncoding, encode_canonical_value};
use mo_host::HostContext;
use mo_vm::{Image, Limits, Outcome, Process};

use super::render::{BenchCounters, BenchStats, CompareVerdict};

pub(super) struct CompiledBenchFile {
    pub image: Image,
    pub entry_module: String,
    pub entry_free_fns: BTreeSet<String>,
    pub generic_entry_fns: BTreeSet<String>,
}

pub(super) struct BenchTarget<'a> {
    pub compiled: &'a CompiledBenchFile,
    pub fn_idx: u32,
    pub label: &'a str,
}

#[derive(Clone, Copy)]
pub(super) struct BenchRunConfig {
    pub trials: u32,
    pub warmup: u32,
    pub limits: Limits,
}

pub(super) fn validate_bench_fn(file: &BytecodeFile, fn_idx: u32, label: &str) -> Result<(), String> {
    let f = &file.functions[fn_idx as usize];
    if !f.parameters.is_empty() {
        let uses_cap = f
            .parameters
            .iter()
            .any(|p| file.types.get(p.ty).kind == TypeKind::Capability);
        if uses_cap {
            return Err(format!(
                "benchmark `{label}` must be pure and cannot use capabilities"
            ));
        }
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

pub(super) fn discover_bench_functions(
    compiled: &CompiledBenchFile,
) -> Result<Vec<(String, u32)>, String> {
    for generic in &compiled.generic_entry_fns {
        if generic.starts_with("bench_") {
            return Err(format!(
                "benchmark `{generic}` cannot be generic; benchmarks must be monomorphic zero-argument functions"
            ));
        }
    }
    let file = compiled.image.file();
    let prefix = format!("{}.", compiled.entry_module);
    let mut found = Vec::new();
    for (idx, f) in file.functions.iter().enumerate() {
        if f.kind != FunctionKind::Function {
            continue;
        }
        let full = file.string(f.name);
        if let Some(short) = full.strip_prefix(&prefix)
            && short.starts_with("bench_")
            && compiled.entry_free_fns.contains(short)
        {
            validate_bench_fn(file, idx as u32, short)?;
            found.push((short.to_string(), idx as u32));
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

pub(super) fn resolve_named_fn(
    compiled: &CompiledBenchFile,
    name: &str,
) -> Result<(String, u32), String> {
    if !name.contains('.') && compiled.generic_entry_fns.contains(name) {
        return Err(format!(
            "benchmark `{name}` cannot be generic; benchmarks must be monomorphic zero-argument functions"
        ));
    }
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
        && td.name.as_deref().is_some_and(|n| n.starts_with("Result("))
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
    strip_module_qualifiers: bool,
) -> Result<(CanonicalEncoding, String), String> {
    let ret_ty = file.functions[fn_idx as usize].result_type;
    let _ = black_box(val);
    if is_result_error(file, ret_ty, val) {
        let shown = value_print_bounded(&file.types, ret_ty, val, true, 128)
            .unwrap_or_else(|| "Error(...)".to_string());
        return Err(format!("benchmark `{label}` returned an error: {shown}"));
    }
    let encoded =
        encode_canonical_value(&file.types, ret_ty, val, strip_module_qualifiers).map_err(|e| {
            format!(
                "benchmark `{label}` result could not be encoded: {}",
                e.refusal_message()
            )
        })?;
    let preview = value_print_bounded(&file.types, ret_ty, val, true, 80)
        .unwrap_or_else(|| "<value>".to_string());
    Ok((encoded, preview))
}

fn outputs_equal(a: &CanonicalEncoding, b: &CanonicalEncoding) -> bool {
    !a.has_nan && !b.has_nan && a.bytes == b.bytes
}

fn run_counted_pass(
    target: &BenchTarget<'_>,
    limits: Limits,
    strip_module_qualifiers: bool,
) -> Result<(BenchCounters, CanonicalEncoding, String), String> {
    let mut proc = Process::new(
        &target.compiled.image,
        limits,
        HostContext::stdio(Vec::new(), Vec::new()),
    );
    let (outcome, steps) = proc.call_with_budget(target.fn_idx, Vec::new(), u64::MAX / 2);
    let val = match outcome {
        Outcome::Returned(v) => v,
        Outcome::Failed(d) | Outcome::Stopped(d) => {
            return Err(format!(
                "benchmark `{}` failed: {}",
                target.label, d.reason
            ));
        }
    };
    if steps == 0 {
        return Err(format!(
            "benchmark `{}` executed 0 VM instructions (dead or empty)",
            target.label
        ));
    }
    let (encoded, preview) = check_return_value(
        target.compiled.image.file(),
        target.fn_idx,
        target.label,
        &val,
        strip_module_qualifiers,
    )?;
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
    target: &BenchTarget<'_>,
    limits: Limits,
    strip_module_qualifiers: bool,
) -> Result<(u64, CanonicalEncoding), String> {
    let mut proc = Process::new(
        &target.compiled.image,
        limits,
        HostContext::stdio(Vec::new(), Vec::new()),
    );
    let start = Instant::now();
    let outcome = proc.call(target.fn_idx, Vec::new());
    let elapsed_ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
    let val = match outcome {
        Outcome::Returned(v) => v,
        Outcome::Failed(d) | Outcome::Stopped(d) => {
            return Err(format!(
                "benchmark `{}` failed: {}",
                target.label, d.reason
            ));
        }
    };
    let (encoded, _) = check_return_value(
        target.compiled.image.file(),
        target.fn_idx,
        target.label,
        &val,
        strip_module_qualifiers,
    )?;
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
        samples_ns[mid - 1].midpoint(samples_ns[mid])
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

pub(super) fn bench_single(
    target: &BenchTarget<'_>,
    cfg: BenchRunConfig,
) -> Result<BenchStats, String> {
    let (counters, expected, preview) = run_counted_pass(target, cfg.limits, false)?;
    for _ in 0..cfg.warmup {
        let (_, enc) = run_timed_trial(target, cfg.limits, false)?;
        if enc.bytes != expected.bytes {
            return Err(format!(
                "benchmark `{}` produced non-deterministic output",
                target.label
            ));
        }
    }
    let mut samples = Vec::with_capacity(cfg.trials as usize);
    for _ in 0..cfg.trials {
        let (ns, enc) = run_timed_trial(target, cfg.limits, false)?;
        if enc.bytes != expected.bytes {
            return Err(format!(
                "benchmark `{}` produced non-deterministic output",
                target.label
            ));
        }
        samples.push(ns);
    }
    Ok(summarize_timings(
        target.label.to_string(),
        samples,
        counters,
        preview,
    ))
}

pub(super) fn bench_ab_pair(
    a: &BenchTarget<'_>,
    b: &BenchTarget<'_>,
    cfg: BenchRunConfig,
) -> Result<(BenchStats, BenchStats, CompareVerdict), String> {
    let (counters_a, enc_a0, preview_a) = run_counted_pass(a, cfg.limits, true)?;
    let (counters_b, enc_b0, preview_b) = run_counted_pass(b, cfg.limits, true)?;
    if !outputs_equal(&enc_a0, &enc_b0) {
        return Err(format!(
            "A/B output mismatch: `{}` returned {preview_a} while `{}` returned {preview_b}",
            a.label, b.label
        ));
    }

    for _ in 0..cfg.warmup {
        let (_, ea) = run_timed_trial(a, cfg.limits, true)?;
        let (_, eb) = run_timed_trial(b, cfg.limits, true)?;
        if !outputs_equal(&ea, &eb) || !outputs_equal(&ea, &enc_a0) {
            return Err(format!(
                "A/B output mismatch during warmup between `{}` and `{}`",
                a.label, b.label
            ));
        }
    }

    let mut samples_a = Vec::with_capacity(cfg.trials as usize);
    let mut samples_b = Vec::with_capacity(cfg.trials as usize);
    for t in 0..cfg.trials {
        let (ns_a, ea, ns_b, eb) = if t % 2 == 0 {
            let (na, ea) = run_timed_trial(a, cfg.limits, true)?;
            let (nb, eb) = run_timed_trial(b, cfg.limits, true)?;
            (na, ea, nb, eb)
        } else {
            let (nb, eb) = run_timed_trial(b, cfg.limits, true)?;
            let (na, ea) = run_timed_trial(a, cfg.limits, true)?;
            (na, ea, nb, eb)
        };
        if !outputs_equal(&ea, &eb) || !outputs_equal(&ea, &enc_a0) {
            return Err(format!(
                "A/B output mismatch on trial {} between `{}` and `{}`",
                t + 1,
                a.label,
                b.label
            ));
        }
        samples_a.push(ns_a);
        samples_b.push(ns_b);
    }

    let stats_a = summarize_timings(a.label.to_string(), samples_a, counters_a, preview_a);
    let stats_b = summarize_timings(b.label.to_string(), samples_b, counters_b, preview_b);
    let verdict = compare_verdict(&stats_a, &stats_b);
    Ok((stats_a, stats_b, verdict))
}
