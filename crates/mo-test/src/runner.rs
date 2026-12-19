use std::collections::BTreeSet;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use mo_base::{DiagBag, Diagnostic, SourceMap, Span};
use mo_bytecode::{BytecodeFile, FunctionKind, NO_INDEX, TypeKind, load as load_bytecode};
use mo_check::{CheckedFuncId, CheckedProgram, CheckedSpec, CheckedSpecKind, ModuleId};
use mo_codegen::compile_verified_services;
use mo_core::verify_program_services;
use mo_def::ErrorCode;
use mo_def::limits::{
    MO_CLI_ANCHOR_INSTRUCTIONS, MO_CLI_DIAGNOSTIC_SIZE, MO_CLI_TEST_WORK, MO_DOOR_PLAN_INPUTS,
    MO_DOOR_PLAN_SEQUENCES, MO_LIMIT_CORE_NODES, MO_LIMIT_DEFECT_TEXT_SIZE, MO_SOURCE_STACK_SIZE,
};
use mo_host::HostContext;
use mo_lower::{LoweredPromise, lower_test_services};
use mo_syntax::SyntaxKind;
use mo_vm::{
    ControlledOutcome, CoverageCollector, Image, Limits, Outcome, Process, SimConfig, SimReport,
    VmTrace, render_defect_raw,
};

use crate::anchors::{check_anchors_counted, program_has_anchors};
use crate::chaos;
use crate::deadline::{Deadline, set_thread_clock_mode, thread_clock_mode};
use crate::promises::{promises_supported, run_promise_test};
use crate::recording::TestRecording;
use crate::render::{
    Observation, ObservationKind, TestOutcome, TestResult, TestTotals, VacuityKind,
    is_black_box_source, runtime_span, write_test_result,
};
use crate::service_tests::run_service_tests;

const RECOVERY_SUFFIX: &str = ".service.recovery";

#[derive(Debug, Clone)]
pub struct TestConfig {
    pub json: bool,
    pub only: Vec<Vec<u8>>,
    pub module: Option<Vec<u8>>,
    pub calls: u64,
    pub seconds: u64,
    pub sequences: u64,
    pub jobs: usize,
    pub limits: Limits,
    pub door_plan: bool,
    pub gated: bool,
    pub first_failure: bool,
    pub chaos: bool,
    pub chaos_seed: u64,
    pub chaos_runs: usize,
    pub sim: bool,
    pub sim_seed: u64,
    pub sim_runs: usize,
    pub sim_duplicates: bool,
    pub sim_crashes: bool,
    pub sim_code_swaps: bool,
    pub sim_rate: Option<u8>,
    pub recording: Option<TestRecording>,
    pub coverage: bool,
    pub lcov: Option<std::path::PathBuf>,
    pub black_box: bool,
    pub mutants_changed: bool,
    pub mutants_base: Option<String>,
}

impl Default for TestConfig {
    fn default() -> Self {
        Self {
            json: false,
            only: Vec::new(),
            module: None,
            calls: MO_DOOR_PLAN_INPUTS,
            seconds: 5,
            sequences: MO_DOOR_PLAN_SEQUENCES,
            jobs: 1,
            limits: Limits::default(),
            door_plan: false,
            gated: false,
            first_failure: false,
            chaos: false,
            chaos_seed: 1,
            chaos_runs: 16,
            sim: false,
            sim_seed: 1,
            sim_runs: 16,
            sim_duplicates: false,
            sim_crashes: false,
            sim_code_swaps: false,
            sim_rate: None,
            recording: None,
            coverage: false,
            lcov: None,
            black_box: false,
            mutants_changed: false,
            mutants_base: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TestSelection {
    pub items: Vec<Observation>,
    pub mistake: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOutcome {
    Passed,
    Failed,
    Stopped,
    OutOfSteps,
}

#[derive(Debug, Clone)]
pub struct GatedCheck {
    pub name: String,
    pub kind: &'static str,
    pub limit: u64,
    pub steps: u64,
    pub outcome: CheckOutcome,
    pub entered: Vec<bool>,
}

#[derive(Debug, Clone)]
pub struct GatedRun {
    pub checks: Vec<GatedCheck>,
    pub use_planned_checks: bool,
    pub record: bool,
    pub shrink: bool,
    pub stop: bool,
    pub limit: u64,
    pub start_limit: u64,
    pub started: bool,
    pub start_steps: u64,
    pub start_entered: Vec<bool>,
    pub ran: usize,
}

pub fn append_function_name(out: &mut String, program: &CheckedProgram, func_id: CheckedFuncId) {
    let func = program.function(func_id);
    let sym = program.interfaces.symbol(func.symbol);
    let mod_name = &program.modules.module(sym.module).name;
    out.push_str(mod_name);
    out.push('.');
    out.push_str(&sym.name);
    let scope = program.interfaces.scope(sym.module);
    if let Some(receiver_idx) = sym.receiver
        && let Some(group) = scope.find_symbol(sym.name.as_bytes())
        && group.overload_count > 1
    {
        out.push('@');
        out.push_str(&scope.symbols[receiver_idx.index()].name);
    }
}

pub fn test_report_error(diags: &mut DiagBag, message: &str, span: Span, detail: Option<&str>) {
    let mut diag = Diagnostic::new(ErrorCode::ToolPipeline, span, message);
    if let Some(d) = detail {
        diag = diag.with_primary_text(d);
    }
    let _ = diags.push(diag);
}

fn format_spec_name(
    program: &CheckedProgram,
    spec: &CheckedSpec,
    kind: ObservationKind,
    work: &mut usize,
) -> Option<String> {
    let mut name = String::new();
    match spec.subject {
        Some(subj) => append_function_name(&mut name, program, subj),
        None => name.push_str(&program.modules.module(spec.module).name),
    }
    name.push('.');
    name.push_str(kind.as_str());
    name.push('.');
    name.push_str(&spec.number.to_string());
    let cost = name.len() + 1;
    if cost > (*work).min(MO_CLI_DIAGNOSTIC_SIZE as usize) {
        return None;
    }
    *work -= cost;
    Some(name)
}

fn format_service_name(
    program: &CheckedProgram,
    module: ModuleId,
    promise_number: Option<u32>,
    work: &mut usize,
) -> Option<String> {
    let mut name = String::from(program.modules.module(module).name.as_str());
    match promise_number {
        None => name.push_str(RECOVERY_SUFFIX),
        Some(num) => {
            name.push_str(".service.promise.");
            name.push_str(&num.to_string());
        }
    }
    let cost = name.len() + 1;
    if cost > (*work).min(MO_CLI_DIAGNOSTIC_SIZE as usize) {
        return None;
    }
    *work -= cost;
    Some(name)
}

struct Candidate {
    obs: Observation,
    module: ModuleId,
    wording: Option<Vec<u8>>,
}

fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() || needle_lower.len() > haystack.len() {
        return false;
    }
    if let (Ok(h), Ok(n)) = (
        std::str::from_utf8(haystack),
        std::str::from_utf8(needle_lower),
    ) {
        return h.to_ascii_lowercase().contains(n);
    }
    let lowered: Vec<u8> = haystack.iter().map(u8::to_ascii_lowercase).collect();
    lowered
        .windows(needle_lower.len())
        .any(|window| window == needle_lower)
}

fn ascii_edit_distance(a: &[u8], b: &[u8]) -> usize {
    let m = b.len();
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut curr = vec![0usize; m + 1];
    for (i, &ac) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[m]
}

fn format_only_pattern(pattern: &[u8]) -> String {
    let raw = String::from_utf8_lossy(pattern);
    let mut out = String::new();
    for (idx, ch) in raw.chars().enumerate() {
        if idx == 80 {
            out.push_str("...");
            break;
        }
        if ch.is_control() {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn candidate_suggestion_rank(pat_lower: &[u8], cand: &Candidate) -> Option<(u8, usize)> {
    if pat_lower.is_empty() || pat_lower.len() > 128 {
        return None;
    }
    let name_lower = cand.obs.name.as_bytes().to_ascii_lowercase();
    if name_lower.starts_with(pat_lower) || pat_lower.starts_with(&name_lower) {
        return Some((0, name_lower.len().abs_diff(pat_lower.len())));
    }
    if contains_ascii_ci(pat_lower, &name_lower) {
        return Some((1, pat_lower.len().saturating_sub(name_lower.len())));
    }
    let max_dist = (pat_lower.len().max(4) / 2).max(3);
    let mut best: Option<(u8, usize)> = None;
    if name_lower.len() <= 128 {
        let dist = ascii_edit_distance(pat_lower, &name_lower);
        if dist <= max_dist {
            best = Some((2, dist));
        }
    }
    if let Some(ref wording) = cand.wording {
        let w_lower = wording.to_ascii_lowercase();
        if w_lower.len() <= 128 {
            let dist = ascii_edit_distance(pat_lower, &w_lower);
            if dist <= max_dist {
                let rank = (2, dist);
                if best.is_none_or(|b| rank < b) {
                    best = Some(rank);
                }
            }
        }
    }
    best
}

fn format_only_mistake(pattern: &[u8], candidates: &[Candidate]) -> String {
    let display = format_only_pattern(pattern);
    if candidates.is_empty() || candidates.len() > 2048 || pattern.len() > 128 {
        return format!("--only '{display}' matched no checks");
    }
    let pat_lower = pattern.to_ascii_lowercase();
    let mut ranked: Vec<(u8, usize, usize)> = Vec::new();
    for (idx, cand) in candidates.iter().enumerate() {
        if let Some((tier, score)) = candidate_suggestion_rank(&pat_lower, cand) {
            ranked.push((tier, score, idx));
        }
    }
    ranked.sort_unstable();
    let mut suggestions: Vec<&str> = Vec::new();
    for (_, _, idx) in ranked {
        let name = candidates[idx].obs.name.as_str();
        if !suggestions.contains(&name) {
            suggestions.push(name);
            if suggestions.len() == 3 {
                break;
            }
        }
    }
    if suggestions.is_empty() {
        format!("--only '{display}' matched no checks")
    } else {
        format!(
            "--only '{display}' matched no checks; did you mean: {}?",
            suggestions.join(", ")
        )
    }
}

fn match_only_pattern(
    pattern: &[u8],
    candidates: &[Candidate],
    selected: &mut [bool],
    work: &mut usize,
) -> Option<bool> {
    let mut exact_hit = false;
    for (idx, cand) in candidates.iter().enumerate() {
        let full_bytes = cand.obs.name.as_bytes();
        let cost = if full_bytes.len() == pattern.len() {
            full_bytes.len() + 1
        } else {
            1
        };
        if cost > *work {
            return None;
        }
        *work -= cost;
        if full_bytes == pattern {
            selected[idx] = true;
            exact_hit = true;
        }
    }
    if exact_hit || pattern.is_empty() {
        return Some(exact_hit);
    }
    let pat_lower = pattern.to_ascii_lowercase();
    let mut sub_hit = false;
    for (idx, cand) in candidates.iter().enumerate() {
        let wording_len = cand.wording.as_ref().map_or(0, Vec::len);
        let cost = cand.obs.name.len() + wording_len + 1;
        if cost > *work {
            return None;
        }
        *work -= cost;
        let name_hit = contains_ascii_ci(cand.obs.name.as_bytes(), &pat_lower);
        let label_hit = cand
            .wording
            .as_deref()
            .is_some_and(|w| contains_ascii_ci(w, &pat_lower));
        if name_hit || label_hit {
            selected[idx] = true;
            sub_hit = true;
        }
    }
    Some(sub_hit)
}

fn passes_module_filters(program: &CheckedProgram, config: &TestConfig, module: ModuleId) -> bool {
    if config.black_box && !program.modules.module(module).is_black_box_test {
        return false;
    }
    if let Some(filter_mod) = &config.module {
        let mod_name = program.modules.module(module).name.as_bytes();
        return filter_mod.as_slice() == mod_name;
    }
    true
}

#[must_use]
pub fn select_tests(
    program: &CheckedProgram,
    config: &TestConfig,
    diags: &mut DiagBag,
) -> Option<TestSelection> {
    let mut total_candidates = (program.specs.len() as u64) + (program.services.len() as u64);
    for svc in &program.services {
        total_candidates += svc.promises.len() as u64;
    }
    if total_candidates > MO_LIMIT_CORE_NODES {
        test_report_error(
            diags,
            "test inventory exceeds tool resources",
            Span::NONE,
            None,
        );
        return None;
    }

    let mut candidates = Vec::new();
    let mut work = MO_CLI_TEST_WORK as usize;

    for (spec_idx, spec) in program.specs.iter().enumerate() {
        let kind = match spec.kind {
            CheckedSpecKind::Anchor => continue,
            CheckedSpecKind::Test => ObservationKind::Test,
            CheckedSpecKind::Example => ObservationKind::Example,
            CheckedSpecKind::Promise => ObservationKind::Promise,
        };
        let m = program.modules.module(spec.module);
        if spec.module.0 != 0 && (m.library || m.is_dependency()) {
            continue;
        }
        let Some(full) = format_spec_name(program, spec, kind, &mut work) else {
            test_report_error(
                diags,
                "test inventory exceeds tool resources",
                Span::NONE,
                None,
            );
            return None;
        };
        let span = m.syntax.tree.node(spec.syntax).span;
        candidates.push(Candidate {
            obs: Observation {
                name: full,
                kind,
                span,
                spec_index: Some(spec_idx),
                service_index: None,
                service_promise_index: None,
                instance_name: None,
                instance_index: None,
            },
            module: spec.module,
            wording: spec.wording.clone(),
        });
    }

    for (svc_idx, svc) in program.services.iter().enumerate() {
        let m = program.modules.module(svc.module);
        if svc.module.0 != 0 && (m.library || m.is_dependency()) {
            continue;
        }
        for j in 0..=svc.promises.len() {
            let (kind, promise_num, span, sp_idx, wording) = if j < svc.promises.len() {
                let p = &svc.promises[j];
                let sp = m.syntax.tree.node(p.spec.syntax).span;
                (
                    ObservationKind::Promise,
                    Some(p.spec.number),
                    sp,
                    Some(j),
                    p.spec.wording.clone(),
                )
            } else {
                let sp = m.syntax.tree.node(svc.syntax).span;
                (ObservationKind::Recovery, None, sp, None, None)
            };
            let Some(full) = format_service_name(program, svc.module, promise_num, &mut work)
            else {
                test_report_error(
                    diags,
                    "test inventory exceeds tool resources",
                    Span::NONE,
                    None,
                );
                return None;
            };
            candidates.push(Candidate {
                obs: Observation {
                    name: full,
                    kind,
                    span,
                    spec_index: None,
                    service_index: Some(svc_idx),
                    service_promise_index: sp_idx,
                    instance_name: None,
                    instance_index: None,
                },
                module: svc.module,
                wording,
            });
        }
    }

    let mut selected = vec![config.only.is_empty(); candidates.len()];
    let mut unmatched_only: Option<usize> = None;
    for (j, pattern) in config.only.iter().enumerate() {
        let Some(hit) = match_only_pattern(pattern, &candidates, &mut selected, &mut work) else {
            test_report_error(
                diags,
                "test inventory exceeds tool resources",
                Span::NONE,
                None,
            );
            return None;
        };
        if !hit && unmatched_only.is_none() {
            unmatched_only = Some(j);
        }
    }

    if let Some(bad_idx) = unmatched_only {
        let mistake = format_only_mistake(&config.only[bad_idx], &candidates);
        return Some(TestSelection {
            items: Vec::new(),
            mistake: Some(mistake),
        });
    }

    let mut items = Vec::new();
    for (idx, cand) in candidates.into_iter().enumerate() {
        if selected[idx] && passes_module_filters(program, config, cand.module) {
            items.push(cand.obs);
        }
    }

    let mistake = items.is_empty().then(|| {
        "test selection matches no examples, promises, tests or recovery checks".to_string()
    });
    Some(TestSelection { items, mistake })
}

#[must_use]
pub fn instantiate_tests(
    selection: &TestSelection,
    promises: &[LoweredPromise],
    diags: &mut DiagBag,
) -> Option<TestSelection> {
    let mut items = Vec::with_capacity(selection.items.len() + promises.len());
    let mut work = MO_CLI_TEST_WORK as usize;
    for obs in &selection.items {
        if items.len() as u64 == MO_LIMIT_CORE_NODES {
            test_report_error(
                diags,
                "test instances exceed tool resources",
                Span::NONE,
                None,
            );
            return None;
        }
        let Some(spec_idx) = obs.spec_index else {
            items.push(obs.clone());
            continue;
        };
        if obs.kind != ObservationKind::Promise {
            items.push(obs.clone());
            continue;
        }
        let before = items.len();
        let length = obs.name.len();
        for (j, promise) in promises.iter().enumerate() {
            if work == 0 {
                test_report_error(
                    diags,
                    "test instances exceed tool resources",
                    Span::NONE,
                    None,
                );
                return None;
            }
            work -= 1;
            if promise.spec.index() != spec_idx {
                continue;
            }
            if length > work || items.len() as u64 == MO_LIMIT_CORE_NODES {
                test_report_error(
                    diags,
                    "test instances exceed tool resources",
                    Span::NONE,
                    None,
                );
                return None;
            }
            work -= length;
            let mut item = obs.clone();
            if promise.name != obs.name {
                item.instance_name = Some(promise.name.clone());
                item.instance_index = Some(j);
            }
            items.push(item);
        }
        if items.len() == before {
            test_report_error(
                diags,
                "selected promise has no concrete instantiation",
                obs.span,
                Some(&obs.name),
            );
            return None;
        }
    }
    Some(TestSelection {
        items,
        mistake: None,
    })
}

fn bind_service(file: &BytecodeFile, program: &CheckedProgram, service_idx: usize) -> Option<u32> {
    let mod_name = &program
        .modules
        .module(program.services[service_idx].module)
        .name;
    let mut found = None;
    for (i, svc) in file.services.iter().enumerate() {
        let bc_mod = file.string(file.modules[svc.module as usize].name);
        if bc_mod == mod_name.as_str() {
            if found.is_some() {
                return None;
            }
            found = Some(i as u32);
        }
    }
    found
}

fn bind_observations(
    file: &BytecodeFile,
    program: &CheckedProgram,
    sources: &SourceMap,
    selection: &TestSelection,
) -> Option<Vec<u32>> {
    #[derive(Clone)]
    struct Key {
        span: Span,
        kind: u8,
        name: String,
        selected: usize,
    }
    let fn_kind_rank = |k: FunctionKind| -> u8 {
        match k {
            FunctionKind::Test => 0,
            FunctionKind::Example => 1,
            FunctionKind::Promise => 2,
            _ => 3,
        }
    };

    let mut functions = vec![NO_INDEX; selection.items.len()];
    let mut index = Vec::new();
    for (i, obs) in selection.items.iter().enumerate() {
        let Some(spec_idx) = obs.spec_index else {
            let svc_idx = obs.service_index?;
            functions[i] = bind_service(file, program, svc_idx)?;
            continue;
        };
        let spec = &program.specs[spec_idx];
        let kind = match spec.kind {
            CheckedSpecKind::Test => fn_kind_rank(FunctionKind::Test),
            CheckedSpecKind::Example => fn_kind_rank(FunctionKind::Example),
            CheckedSpecKind::Promise => fn_kind_rank(FunctionKind::Promise),
            CheckedSpecKind::Anchor => return None,
        };
        let name = obs
            .instance_name
            .as_deref()
            .unwrap_or(&obs.name)
            .to_string();
        index.push(Key {
            span: obs.span,
            kind,
            name,
            selected: i,
        });
    }
    index.sort_by(|a, b| {
        (
            a.span.file,
            a.span.start,
            a.span.end,
            a.kind,
            a.name.as_str(),
        )
            .cmp(&(
                b.span.file,
                b.span.start,
                b.span.end,
                b.kind,
                b.name.as_str(),
            ))
    });

    for (fn_idx, func) in file.functions.iter().enumerate() {
        if !matches!(
            func.kind,
            FunctionKind::Test | FunctionKind::Example | FunctionKind::Promise
        ) {
            continue;
        }
        let dbg = &file.debug[fn_idx];
        let span = runtime_span(file, sources, dbg.file, dbg.start, dbg.end);
        let kind = fn_kind_rank(func.kind);
        let name = file.string(func.name);
        let Ok(pos) = index.binary_search_by(|k| {
            (
                k.span.file,
                k.span.start,
                k.span.end,
                k.kind,
                k.name.as_str(),
            )
                .cmp(&(span.file, span.start, span.end, kind, name))
        }) else {
            continue;
        };
        let sel_idx = index[pos].selected;
        let obs = &selection.items[sel_idx];
        let spec_idx = obs.spec_index?;
        let spec = &program.specs[spec_idx];
        let is_promise = func.kind == FunctionKind::Promise;
        let want_params = if is_promise { spec.parameters.len() } else { 0 };
        let want_ret = if is_promise {
            TypeKind::Int
        } else {
            TypeKind::Unit
        };
        if func.parameters.len() != want_params
            || file.types.get(func.result_type).kind != want_ret
            || functions[sel_idx] != NO_INDEX
        {
            return None;
        }
        functions[sel_idx] = fn_idx as u32;
    }

    if functions.contains(&NO_INDEX) {
        return None;
    }
    Some(functions)
}

fn assertion_span(program: &CheckedProgram, spec: &CheckedSpec, failed: Span) -> Span {
    let tree = &program.modules.module(spec.module).syntax.tree;
    let mut best = Span::NONE;
    for expr in &spec.body.items {
        let node = tree.node(expr.syntax);
        if node.kind == SyntaxKind::Assert
            && node.span.file == failed.file
            && node.span.start <= failed.start
            && node.span.end >= failed.end
            && (best.file == u32::MAX
                || (node.span.end - node.span.start) < (best.end - best.start))
        {
            best = node.span;
        }
    }
    best
}

pub(crate) fn record_sim_report(
    sim: &mut crate::render::SimReceiptStats,
    config: &TestConfig,
    rep: Option<&mo_vm::SimReport>,
) {
    sim.ran = true;
    sim.chaos |= config.chaos;
    sim.seed = config.sim_seed;
    sim.runs += 1;
    if let Some(r) = rep {
        for f in &r.faults {
            if f.kind.starts_with("crash(") {
                sim.crashes_injected += 1;
            } else if f.kind.starts_with("duplicate(") {
                sim.duplicates_injected += 1;
            } else if f.kind.starts_with("reorder(") {
                sim.reorders_injected += 1;
            } else if f.kind.starts_with("timer_storm(") {
                sim.timer_storms_injected += 1;
            } else if f.kind.starts_with("code_swap(") {
                sim.code_swaps_injected += 1;
            }
        }
    }
}

pub(crate) fn record_chaos_report(
    chaos: &mut crate::render::ChaosReceiptStats,
    config: &TestConfig,
    controller: Option<&mo_host::chaos::ChaosController>,
) {
    chaos.ran = true;
    chaos.seed = config.chaos_seed;
    chaos.runs += 1;
    if let Some(ctrl) = controller {
        chaos.faults_injected += ctrl.recorded_faults().len() as u64;
    }
}

pub(crate) fn build_sim_config(
    config: &TestConfig,
    seed: u64,
    active_faults: Option<BTreeSet<usize>>,
) -> SimConfig {
    let mut sim = SimConfig::vopr(seed);
    if config.sim_duplicates || (config.sim && config.chaos) {
        sim.duplicate_rate_pct = config.sim_rate.unwrap_or(25);
    }
    if config.sim_crashes || (config.sim && config.chaos) {
        sim.crash_rate_pct = config.sim_rate.unwrap_or(20);
    }
    if config.sim_code_swaps || (config.sim && config.chaos) {
        sim.code_swap_rate_pct = config.sim_rate.unwrap_or(15);
    }
    sim.active_faults = active_faults;
    sim
}

pub(crate) fn format_sim_reproduce(sim: &SimConfig, chaos: bool, sim_rate: Option<u8>) -> String {
    let mut repro = format!("mo test --sim --seed {}", sim.seed);
    if chaos {
        repro.push_str(" --chaos");
    } else {
        if sim.duplicate_rate_pct > 0 {
            repro.push_str(" --sim-duplicates");
        }
        if sim.crash_rate_pct > 0 {
            repro.push_str(" --sim-crashes");
        }
        if sim.code_swap_rate_pct > 0 {
            repro.push_str(" --sim-code-swaps");
        }
    }
    if let Some(rate) = sim_rate {
        repro.push_str(&format!(" --sim-rate {rate}"));
    }
    repro
}

pub(crate) fn chaos_rate_for_seed(config: &TestConfig, seed: u64) -> u8 {
    config
        .sim_rate
        .unwrap_or_else(|| chaos::CHAOS_RATES[(seed as usize) % chaos::CHAOS_RATES.len()])
}

pub(crate) fn format_chaos_reproduce(seed: u64, sim: bool, sim_rate: Option<u8>) -> String {
    let mut repro = if sim {
        format!("mo test --sim --chaos --seed {seed}")
    } else {
        format!("mo test --chaos --seed {seed}")
    };
    if let Some(rate) = sim_rate {
        repro.push_str(&format!(" --sim-rate {rate}"));
    }
    repro
}

type RunOnceOutput = (
    Option<Outcome>,
    Option<mo_host::chaos::ChaosController>,
    Option<SimReport>,
    Option<(mo_host::trace::TraceRecorder, u64)>,
);

fn run_once_on(
    config: &TestConfig,
    image: &Image,
    function: u32,
    chaos: Option<(u64, u8, Option<BTreeSet<usize>>)>,
    sim: Option<SimConfig>,
    record: bool,
) -> RunOnceOutput {
    let mut host = HostContext::stdio(Vec::new(), Vec::new());
    let controller = chaos.map(|(seed, rate, allowed)| {
        mo_host::chaos::ChaosController::new(mo_host::chaos::ChaosConfig {
            seed,
            fault_rate_percent: rate,
            max_clock_jitter_us: 50_000,
            allowed_faults: allowed,
        })
    });
    if let Some(c) = &controller {
        host.set_chaos(c.clone());
    }
    let recorder = if record {
        config
            .recording
            .as_ref()
            .map(|cfg| cfg.start(function, &mut host))
    } else {
        None
    };
    let mut process = Process::new(image, config.limits, host);
    if let Some(sim_cfg) = sim {
        process.set_sim_config(Some(sim_cfg));
    }
    let (controlled, steps) = if !config.door_plan || config.gated {
        process.call_controlled_counted(function, Vec::new(), None)
    } else {
        match Deadline::start(u32::try_from(config.seconds).unwrap_or(u32::MAX)) {
            Ok(mut deadline) => {
                let mut keep = || deadline.running();
                process.call_controlled_counted(function, Vec::new(), Some(&mut keep))
            }
            Err(_) => (ControlledOutcome::Cancelled, 0),
        }
    };
    let sim_report: Option<SimReport> = process.take_sim_report();
    let outcome = match controlled {
        ControlledOutcome::Cancelled => None,
        ControlledOutcome::Returned(v) => Some(Outcome::Returned(v)),
        ControlledOutcome::Failed(d) => Some(Outcome::Failed(d)),
        ControlledOutcome::Stopped(d) => Some(Outcome::Stopped(d)),
    };
    (
        outcome,
        controller,
        sim_report,
        recorder.map(|recorder| (recorder, steps)),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "parallel seed fan-out needs the execution context to instantiate worker images"
)]
fn scan_seeds_parallel(
    config: &TestConfig,
    image: &Image,
    wire: &[u8],
    anchors: bool,
    coverage: Option<&CoverageCollector>,
    function: u32,
    runs: usize,
    base_seed: u64,
    is_sim: bool,
    seed_jobs: usize,
    totals: &mut TestTotals,
) -> Option<usize> {
    let worker_count = seed_jobs.max(1).min(runs);
    let next_idx = AtomicUsize::new(0);
    let lowest_fail = AtomicUsize::new(usize::MAX);
    let stats_lock: Mutex<
        Vec<(
            usize,
            crate::render::SimReceiptStats,
            crate::render::ChaosReceiptStats,
        )>,
    > = Mutex::new(Vec::new());
    let clock_mode = thread_clock_mode();

    let run_worker = |worker_image: &Image| {
        let mut local_entries = Vec::new();
        loop {
            let i = next_idx.fetch_add(1, Ordering::Relaxed);
            if i >= runs || i >= lowest_fail.load(Ordering::Acquire) {
                break;
            }
            let seed = base_seed.wrapping_add(i as u64);
            let rate = chaos_rate_for_seed(config, seed);
            let chaos_opt = if is_sim {
                config.chaos.then_some((seed, rate, None))
            } else {
                Some((seed, rate, None))
            };
            let sim_opt = is_sim.then(|| build_sim_config(config, seed, None));
            let (out, controller, sim_report, _) =
                run_once_on(config, worker_image, function, chaos_opt, sim_opt, false);
            let mut one_sim = crate::render::SimReceiptStats::default();
            let mut one_chaos = crate::render::ChaosReceiptStats::default();
            if is_sim {
                record_sim_report(&mut one_sim, config, sim_report.as_ref());
            }
            if config.chaos {
                record_chaos_report(&mut one_chaos, config, controller.as_ref());
            }
            local_entries.push((i, one_sim, one_chaos));
            if !matches!(out, Some(Outcome::Returned(_))) {
                lowest_fail.fetch_min(i, Ordering::AcqRel);
                break;
            }
        }
        if let Ok(mut guard) = stats_lock.lock() {
            guard.extend(local_entries);
        }
    };

    std::thread::scope(|s| {
        for _ in 1..worker_count {
            let _ = std::thread::Builder::new()
                .name("mo-sim-worker".to_string())
                .stack_size(MO_SOURCE_STACK_SIZE as usize)
                .spawn_scoped(s, || {
                    set_thread_clock_mode(clock_mode);
                    let Ok(bc_file) = load_bytecode(wire) else {
                        return;
                    };
                    let init = if anchors {
                        Image::init_bounded(bc_file, config.limits, MO_CLI_ANCHOR_INSTRUCTIONS)
                    } else {
                        Image::init(bc_file, config.limits)
                    };
                    let Ok(mut worker_image) = init else {
                        return;
                    };
                    if let Some(cov) = coverage {
                        worker_image.enable_coverage(cov.clone());
                    }
                    run_worker(&worker_image);
                });
        }
        run_worker(image);
    });

    let min_fail = lowest_fail.load(Ordering::Acquire);
    if let Ok(mut entries) = stats_lock.into_inner() {
        entries.sort_by_key(|(idx, _, _)| *idx);
        for (idx, sim_st, chaos_st) in entries {
            if idx > min_fail {
                break;
            }
            let tmp = crate::render::ReceiptMetrics {
                sim: sim_st,
                chaos: chaos_st,
                ..Default::default()
            };
            totals.receipt.merge(&tmp);
        }
    }

    (min_fail < usize::MAX).then_some(min_fail)
}

#[expect(
    clippy::too_many_arguments,
    reason = "matches C run_one signature across plain, promise, and service observations"
)]
fn run_one(
    config: &TestConfig,
    program: &CheckedProgram,
    image: &Image,
    wire: &[u8],
    anchors: bool,
    coverage: Option<&CoverageCollector>,
    seed_jobs: usize,
    sources: &SourceMap,
    items: &[Observation],
    function: u32,
    output: &mut dyn Write,
    diags: &mut DiagBag,
    totals: &mut TestTotals,
) -> bool {
    let obs = &items[0];
    if obs.spec_index.is_none() {
        return run_service_tests(
            config.json,
            config.sequences,
            config.first_failure,
            config.limits,
            program,
            image,
            sources,
            items,
            function,
            output,
            diags,
            totals,
        );
    }
    if obs.kind == ObservationKind::Promise {
        return run_promise_test(
            config, program, image, wire, anchors, coverage, seed_jobs, sources, obs, function,
            output, diags, totals,
        );
    }

    let file = image.file();
    let start = Instant::now();

    let run_once = |chaos: Option<(u64, u8, Option<BTreeSet<usize>>)>, sim: Option<SimConfig>| {
        run_once_on(config, image, function, chaos, sim, true)
    };

    let mut chaos_note: Option<String> = None;
    let mut sim_note: Option<String> = None;
    let mut recorded = None;
    let outcome_opt = if config.sim {
        let runs = config.sim_runs.max(1);
        let parallel_first_fail = if runs > 1 && seed_jobs > 1 && !wire.is_empty() {
            match scan_seeds_parallel(
                config,
                image,
                wire,
                anchors,
                coverage,
                function,
                runs,
                config.sim_seed,
                true,
                seed_jobs,
                totals,
            ) {
                Some(idx) => Some(idx),
                None => Some(usize::MAX),
            }
        } else {
            None
        };
        let mut outcome_acc = if parallel_first_fail == Some(usize::MAX) {
            Some(Some(Outcome::Returned(mo_heap::Value::Unit)))
        } else {
            None
        };
        let iter_range = match parallel_first_fail {
            Some(usize::MAX) => 0..0,
            Some(idx) => idx..(idx + 1),
            None => 0..runs,
        };
        for i in iter_range {
            let seed = config.sim_seed.wrapping_add(i as u64);
            let rate = chaos_rate_for_seed(config, seed);
            let chaos_opt = config.chaos.then_some((seed, rate, None));
            let sim_cfg = build_sim_config(config, seed, None);
            let (out, controller, sim_report, recording) =
                run_once(chaos_opt.clone(), Some(sim_cfg.clone()));
            if parallel_first_fail.is_none() {
                record_sim_report(&mut totals.receipt.sim, config, sim_report.as_ref());
                if config.chaos {
                    record_chaos_report(&mut totals.receipt.chaos, config, controller.as_ref());
                }
            }
            let Some(out) = out else {
                outcome_acc = None;
                break;
            };
            if matches!(out, Outcome::Returned(_)) {
                outcome_acc = Some(Some(out));
                continue;
            }
            if config.first_failure {
                let total = sim_report.as_ref().map_or(0, |r| r.faults.len());
                let trace_desc = sim_report.map_or_else(String::new, |r| r.short_trace(12));
                let repro = format_sim_reproduce(&sim_cfg, config.chaos, config.sim_rate);
                sim_note = Some(format!(
                    "sim seed {seed}; minimal faults ({total} of {total}): unshrunk; trace: {trace_desc}; reproduce: {repro}"
                ));
                outcome_acc = Some(Some(out));
                recorded = recording;
                break;
            }
            let total_initial_faults = sim_report.as_ref().map_or(0, |r| r.faults.len());
            let mut base_sim = sim_cfg;
            let mut active_chaos_opt = chaos_opt.clone();
            if active_chaos_opt.is_some() {
                let (again, _, _, _) = run_once(None, Some(base_sim.clone()));
                if !matches!(again, Some(Outcome::Returned(_)) | None) {
                    active_chaos_opt = None;
                }
            }
            let try_disable = |candidate: &SimConfig,
                               c_opt: Option<(u64, u8, Option<BTreeSet<usize>>)>|
             -> bool {
                let (again, _, _, _) = run_once(c_opt, Some(candidate.clone()));
                !matches!(again, Some(Outcome::Returned(_)) | None)
            };
            if base_sim.enable_jitter {
                let mut cand = base_sim.clone();
                cand.enable_jitter = false;
                if try_disable(&cand, active_chaos_opt.clone()) {
                    base_sim = cand;
                }
            }
            if base_sim.enable_timer_storms {
                let mut cand = base_sim.clone();
                cand.enable_timer_storms = false;
                if try_disable(&cand, active_chaos_opt.clone()) {
                    base_sim = cand;
                }
            }
            if base_sim.enable_reorder {
                let mut cand = base_sim.clone();
                cand.enable_reorder = false;
                if try_disable(&cand, active_chaos_opt.clone()) {
                    base_sim = cand;
                }
            }
            if base_sim.duplicate_rate_pct > 0 {
                let mut cand = base_sim.clone();
                cand.duplicate_rate_pct = 0;
                if try_disable(&cand, active_chaos_opt.clone()) {
                    base_sim = cand;
                }
            }
            if base_sim.crash_rate_pct > 0 {
                let mut cand = base_sim.clone();
                cand.crash_rate_pct = 0;
                if try_disable(&cand, active_chaos_opt.clone()) {
                    base_sim = cand;
                }
            }
            if base_sim.code_swap_rate_pct > 0 {
                let mut cand = base_sim.clone();
                cand.code_swap_rate_pct = 0;
                if try_disable(&cand, active_chaos_opt.clone()) {
                    base_sim = cand;
                }
            }
            let (_, pruned_controller, pruned_report, _) =
                run_once(active_chaos_opt.clone(), Some(base_sim.clone()));
            let fired_events = pruned_report
                .as_ref()
                .map_or_else(Vec::new, |r| r.faults.clone());
            let fired: Vec<usize> = fired_events.iter().map(|e| e.index).collect();
            let mut reproduces = |subset: &BTreeSet<usize>| -> bool {
                let mut cfg = base_sim.clone();
                cfg.active_faults = Some(subset.clone());
                let (again, _, _, _) = run_once(active_chaos_opt.clone(), Some(cfg));
                !matches!(again, Some(Outcome::Returned(_)) | None)
            };
            let minimal = chaos::shrink_ddmin(&mut reproduces, &fired);
            let minimal_set: BTreeSet<usize> = minimal.iter().copied().collect();
            let mut final_cfg = base_sim;
            final_cfg.active_faults = Some(minimal_set);

            let mut final_chaos_opt = active_chaos_opt.clone();
            if active_chaos_opt.is_some()
                && let Some(ctrl) = pruned_controller
            {
                let host_events = ctrl.recorded_faults();
                let host_fired: Vec<usize> = host_events.iter().map(|e| e.index).collect();
                let mut reproduces_host = |subset: &BTreeSet<usize>| -> bool {
                    let (again, _, _, _) = run_once(
                        Some((seed, rate, Some(subset.clone()))),
                        Some(final_cfg.clone()),
                    );
                    !matches!(again, Some(Outcome::Returned(_)) | None)
                };
                let min_host = chaos::shrink_chaos_faults(&mut reproduces_host, &host_fired);
                let host_desc = if min_host.is_empty() {
                    "no host chaos fault needed".to_string()
                } else {
                    min_host
                        .iter()
                        .filter_map(|idx| {
                            host_events
                                .iter()
                                .find(|e| e.index == *idx)
                                .map(|e| format!("#{} {}", e.index, e.kind))
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let chaos_repro = format_chaos_reproduce(seed, true, config.sim_rate);
                chaos_note = Some(format!(
                    "chaos seed {seed} rate {rate}%; minimal chaos faults ({} of {}): {host_desc}; reproduce: {chaos_repro}",
                    min_host.len(),
                    host_fired.len()
                ));
                final_chaos_opt = Some((seed, rate, Some(min_host.into_iter().collect())));
            }

            let (minimal_out, _, minimal_report, minimal_recording) =
                run_once(final_chaos_opt.clone(), Some(final_cfg.clone()));
            let minimal_reproduced = minimal_out
                .as_ref()
                .is_some_and(|m| !matches!(m, Outcome::Returned(_)));
            let active_report = if minimal_reproduced {
                minimal_report.or(pruned_report).or(sim_report)
            } else {
                sim_report.or(pruned_report)
            };
            let actual_faults = active_report
                .as_ref()
                .map_or_else(Vec::new, |r| r.faults.clone());
            let fault_desc = if actual_faults.is_empty() {
                if chaos_note.is_some() {
                    "host chaos fault triggered failure".to_string()
                } else {
                    "no injected fault needed".to_string()
                }
            } else {
                actual_faults
                    .iter()
                    .map(|e| format!("#{} {}", e.index, e.kind))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let trace_desc = active_report.map_or_else(String::new, |r| r.short_trace(12));
            let repro =
                format_sim_reproduce(&final_cfg, final_chaos_opt.is_some(), config.sim_rate);
            sim_note = Some(format!(
                "sim seed {seed}; minimal faults ({} of {}): {fault_desc}; trace: {trace_desc}; reproduce: {repro}",
                actual_faults.len(),
                total_initial_faults
            ));
            if minimal_reproduced && let Some(mout) = minimal_out {
                outcome_acc = Some(Some(mout));
                recorded = minimal_recording;
            } else {
                outcome_acc = Some(Some(out));
                recorded = recording;
            }
            break;
        }
        outcome_acc.unwrap_or_default()
    } else if config.chaos {
        let runs = config.chaos_runs.max(1);
        let parallel_first_fail = if runs > 1 && seed_jobs > 1 && !wire.is_empty() {
            match scan_seeds_parallel(
                config,
                image,
                wire,
                anchors,
                coverage,
                function,
                runs,
                config.chaos_seed,
                false,
                seed_jobs,
                totals,
            ) {
                Some(idx) => Some(idx),
                None => Some(usize::MAX),
            }
        } else {
            None
        };
        let mut outcome_acc = if parallel_first_fail == Some(usize::MAX) {
            Some(Some(Outcome::Returned(mo_heap::Value::Unit)))
        } else {
            None
        };
        let iter_range = match parallel_first_fail {
            Some(usize::MAX) => 0..0,
            Some(idx) => idx..(idx + 1),
            None => 0..runs,
        };
        for i in iter_range {
            let seed = config.chaos_seed.wrapping_add(i as u64);
            let rate = chaos_rate_for_seed(config, seed);
            let (out, controller, _, recording) = run_once(Some((seed, rate, None)), None);
            if parallel_first_fail.is_none() {
                record_chaos_report(&mut totals.receipt.chaos, config, controller.as_ref());
            }
            let Some(out) = out else {
                outcome_acc = None;
                break;
            };
            if matches!(out, Outcome::Returned(_)) {
                outcome_acc = Some(Some(out));
                continue;
            }
            if config.first_failure {
                let total = controller.map_or(0, |c| c.recorded_faults().len());
                let chaos_repro = format_chaos_reproduce(seed, false, config.sim_rate);
                chaos_note = Some(format!(
                    "chaos seed {seed} rate {rate}%; minimal chaos faults ({total} of {total}): unshrunk; reproduce: {chaos_repro}"
                ));
                outcome_acc = Some(Some(out));
                recorded = recording;
                break;
            }
            let fired_events = controller.map_or_else(Vec::new, |c| c.recorded_faults());
            let fired: Vec<usize> = fired_events.iter().map(|e| e.index).collect();
            let mut reproduces = |subset: &BTreeSet<usize>| -> bool {
                let (again, _, _, _) = run_once(Some((seed, rate, Some(subset.clone()))), None);
                !matches!(again, Some(Outcome::Returned(_)) | None)
            };
            let minimal = chaos::shrink_chaos_faults(&mut reproduces, &fired);
            let minimal_set: BTreeSet<usize> = minimal.iter().copied().collect();
            let (minimal_out, _, _, minimal_recording) =
                run_once(Some((seed, rate, Some(minimal_set))), None);
            let fault_desc = if minimal.is_empty() {
                "no injected fault needed".to_string()
            } else {
                minimal
                    .iter()
                    .filter_map(|idx| {
                        fired_events
                            .iter()
                            .find(|e| e.index == *idx)
                            .map(|e| format!("#{} {}", e.index, e.kind))
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let chaos_repro = format_chaos_reproduce(seed, false, config.sim_rate);
            chaos_note = Some(format!(
                "chaos seed {seed} rate {rate}%; minimal chaos faults ({} of {}): {fault_desc}; reproduce: {chaos_repro}",
                minimal.len(),
                fired.len()
            ));
            if let Some(mout) = minimal_out
                && !matches!(mout, Outcome::Returned(_))
            {
                outcome_acc = Some(Some(mout));
                recorded = minimal_recording;
            } else {
                outcome_acc = Some(Some(out));
                recorded = recording;
            }
            break;
        }
        outcome_acc.unwrap_or_default()
    } else {
        let (out, _, _, recording) = run_once(None, None);
        recorded = recording;
        out
    };
    let Some(outcome_raw) = outcome_opt else {
        totals.timed_out += 1;
        totals
            .receipt
            .record_timeout(obs.kind, is_black_box_source(sources, obs.span));
        test_report_error(
            diags,
            "example interrupted before its outcome was known",
            obs.span,
            Some(&obs.name),
        );
        return true;
    };
    let elapsed_us = start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;

    let (outcome, defect_opt, line) = match outcome_raw {
        Outcome::Returned(_) => {
            totals.passed += 1;
            (TestOutcome::Passed, None, Span::NONE)
        }
        Outcome::Failed(defect) => {
            totals.failed += 1;
            if obs.kind == ObservationKind::Example {
                totals.failed_examples += 1;
            } else if obs.kind == ObservationKind::Test {
                totals.failed_tests += 1;
            }
            let line = if obs.kind == ObservationKind::Test
                && let Some(spec_idx) = obs.spec_index
            {
                let failed_span = defect
                    .frames
                    .first()
                    .and_then(|f| f.span)
                    .map_or(Span::NONE, |(f, s, e)| runtime_span(file, sources, f, s, e));
                assertion_span(program, &program.specs[spec_idx], failed_span)
            } else {
                Span::NONE
            };
            (TestOutcome::Failed, Some(defect), line)
        }
        Outcome::Stopped(defect) => {
            totals.stopped += 1;
            if obs.kind == ObservationKind::Test {
                totals.stopped_tests += 1;
            }
            (TestOutcome::Stopped, Some(defect), Span::NONE)
        }
    };

    totals.receipt.record_outcome(
        obs.kind,
        outcome,
        VacuityKind::None,
        is_black_box_source(sources, obs.span),
    );

    if let (Some(config), Some((recorder, steps)), Some(defect)) =
        (&config.recording, recorded, &defect_opt)
    {
        let outcome = crate::recording::defect_outcome(defect, outcome);
        config.write(recorder.finish(outcome, steps), file, &[], obs, diags);
    }

    let result = TestResult {
        observation: obs,
        file,
        outcome,
        vacuity: VacuityKind::None,
        defect: defect_opt.as_ref(),
        line,
        microseconds: elapsed_us,
        promise: None,
        recovery: None,
        chaos_note: chaos_note.as_deref(),
        sim_note: sim_note.as_deref(),
    };
    let shown = write_test_result(output, config.json, sources, &result);
    if !shown {
        test_report_error(
            diags,
            "test result could not be rendered or written completely",
            obs.span,
            Some(&obs.name),
        );
    }
    shown
}

fn observation_full_name(obs: &Observation) -> &str {
    obs.instance_name.as_deref().unwrap_or(&obs.name)
}

fn compute_owners(
    file: &BytecodeFile,
    program: &CheckedProgram,
    sources: &SourceMap,
) -> Vec<Option<usize>> {
    let mut owners = vec![None; file.functions.len()];
    for (b, func) in file.functions.iter().enumerate() {
        if func.spec_code {
            continue;
        }
        let dbg = &file.debug[b];
        let code = runtime_span(file, sources, dbg.file, dbg.start, dbg.end);
        for (i, cf) in program.functions.iter().enumerate() {
            let sym = program.interfaces.symbol(cf.symbol);
            let span = sym.declaration_span;
            if span.file == code.file && span.start <= code.start && code.end <= span.end {
                owners[b] = Some(i);
                break;
            }
        }
    }
    owners
}

fn attribute_entered(entered: &[bool], owners: &[Option<usize>], fn_count: usize) -> Vec<bool> {
    let mut out = vec![false; fn_count];
    for (b, &hit) in entered.iter().enumerate() {
        if hit && let Some(owner) = owners[b] {
            out[owner] = true;
        }
    }
    out
}

fn order_gated_checks(
    selection: &TestSelection,
    run: &mut GatedRun,
    diags: &mut DiagBag,
) -> Option<Vec<usize>> {
    if !run.use_planned_checks {
        let default_limit = if run.limit == 0 { u64::MAX } else { run.limit };
        run.checks = selection
            .items
            .iter()
            .map(|obs| GatedCheck {
                name: observation_full_name(obs).to_string(),
                kind: obs.kind.as_str(),
                limit: default_limit,
                steps: 0,
                outcome: CheckOutcome::Passed,
                entered: Vec::new(),
            })
            .collect();
    }
    let mut order = Vec::with_capacity(run.checks.len());
    let mut work = MO_CLI_TEST_WORK as usize;
    for check in &run.checks {
        let mut found = None;
        for (i, obs) in selection.items.iter().enumerate() {
            if observation_full_name(obs) == check.name.as_str() {
                found = Some(i);
                break;
            }
            if work == 0 {
                test_report_error(
                    diags,
                    "gated checks exceed tool resources",
                    Span::NONE,
                    None,
                );
                return None;
            }
            work -= 1;
        }
        let Some(idx) = found else {
            test_report_error(
                diags,
                "a planned check is not in the program",
                Span::NONE,
                Some(&check.name),
            );
            return None;
        };
        order.push(idx);
    }
    Some(order)
}

#[expect(
    clippy::too_many_arguments,
    reason = "matches C mo_test_program orchestration with optional gated trace"
)]
fn test_program(
    config: &TestConfig,
    program: &CheckedProgram,
    selection: &TestSelection,
    wire: &[u8],
    sources: &SourceMap,
    output: &mut dyn Write,
    diags: &mut DiagBag,
    totals: &mut TestTotals,
    gated: Option<&mut GatedRun>,
) {
    let configured;
    let config = if config.recording.is_some() {
        use sha2::{Digest, Sha256};
        configured = TestConfig {
            recording: config.recording.clone().map(|mut record| {
                record.digest = Sha256::digest(wire).into();
                record
            }),
            ..config.clone()
        };
        &configured
    } else {
        config
    };
    let bc_file = match load_bytecode(wire) {
        Ok(f) => f,
        Err(err) => {
            test_report_error(
                diags,
                "compiled bytecode could not be loaded",
                Span::NONE,
                Some(err.reason),
            );
            return;
        }
    };

    let Some(functions) = bind_observations(&bc_file, program, sources, selection) else {
        test_report_error(
            diags,
            "selected observations could not be bound to compiled functions",
            Span::NONE,
            None,
        );
        return;
    };

    let mut gated = gated;
    let mut gated_order = Vec::new();
    let mut gated_owners = Vec::new();
    let mut initial_trace = None;
    if let Some(ref mut run) = gated {
        let Some(ord) = order_gated_checks(selection, run, diags) else {
            return;
        };
        gated_order = ord;
        let entered = run.record.then(|| vec![false; bc_file.functions.len()]);
        if run.record {
            gated_owners = compute_owners(&bc_file, program, sources);
        }
        initial_trace = Some(VmTrace {
            steps: 0,
            limit: run.start_limit,
            entered,
            coverage: None,
        });
    }

    let anchors = program_has_anchors(program);
    let init_res = if let Some(trace) = initial_trace {
        Image::init_traced(bc_file, config.limits, trace)
    } else if anchors {
        Image::init_bounded(bc_file, config.limits, MO_CLI_ANCHOR_INSTRUCTIONS)
    } else {
        Image::init(bc_file, config.limits)
    };

    let mut image = match init_res {
        Ok(img) => img,
        Err(boxed) => {
            let (bc_err_file, defect) = *boxed;
            let raw = render_defect_raw(&bc_err_file, &defect);
            let detail = if raw.len() <= MO_LIMIT_DEFECT_TEXT_SIZE as usize {
                raw
            } else {
                defect.reason.clone()
            };
            let span = defect
                .frames
                .first()
                .and_then(|f| f.span)
                .map_or(Span::NONE, |(f, s, e)| {
                    runtime_span(&bc_err_file, sources, f, s, e)
                });
            let _ = diags.push(
                Diagnostic::new(
                    ErrorCode::ToolTestInitialization,
                    span,
                    "program initialization stopped before tests could run",
                )
                .with_primary_text(detail),
            );
            if let Some(run) = gated {
                run.started = false;
            }
            return;
        }
    };

    let (started, passed_anchors, total_anchors) =
        check_anchors_counted(&image, config.limits, sources, program, diags);
    totals.receipt.anchors.total += total_anchors;
    totals.receipt.anchors.passed += passed_anchors;
    if let Some(ref mut run) = gated {
        run.started = started;
        run.start_steps = image.trace_steps();
        if run.record
            && let Some(ent) = image.trace_entered()
        {
            run.start_entered = attribute_entered(&ent, &gated_owners, program.functions.len());
        }
    }
    if !started {
        return;
    }

    let coverage = config
        .coverage
        .then(|| CoverageCollector::new(image.file()));
    if let Some(coverage) = &coverage {
        image.enable_coverage(coverage.clone());
    }

    if let Some(run) = gated {
        for (k, &sel_idx) in gated_order.iter().enumerate() {
            let check_limit = run.checks[k].limit;
            image.set_trace_check(check_limit, run.record);
            let before = *totals;
            let more = run_one(
                config,
                program,
                &image,
                wire,
                anchors,
                coverage.as_ref(),
                1,
                sources,
                &selection.items[sel_idx..=sel_idx],
                functions[sel_idx],
                output,
                diags,
                totals,
            );
            let steps = image.trace_steps();
            let check = &mut run.checks[k];
            check.steps = steps;
            if steps > check.limit {
                check.outcome = CheckOutcome::OutOfSteps;
            } else if totals.passed != before.passed {
                check.outcome = CheckOutcome::Passed;
            } else if totals.failed != before.failed {
                check.outcome = CheckOutcome::Failed;
            } else if totals.stopped != before.stopped {
                check.outcome = CheckOutcome::Stopped;
            } else {
                return;
            }
            if run.record
                && let Some(ent) = image.trace_entered()
            {
                check.entered = attribute_entered(&ent, &gated_owners, program.functions.len());
            }
            run.ran = k + 1;
            if !more || (run.stop && check.outcome != CheckOutcome::Passed) {
                return;
            }
        }
    } else {
        let mut groups: Vec<(usize, usize)> = Vec::new();
        let mut i = 0usize;
        while i < selection.items.len() {
            let obs = &selection.items[i];
            let mut count = 1usize;
            while obs.spec_index.is_none()
                && i + count < selection.items.len()
                && selection.items[i + count].service_index == obs.service_index
            {
                count += 1;
            }
            groups.push((i, i + count));
            i += count;
        }

        let workers = config.jobs.max(1).min(groups.len().max(1));
        if workers <= 1 || groups.len() <= 1 {
            let seed_jobs = config.jobs.max(1);
            for &(start, end) in &groups {
                if !run_one(
                    config,
                    program,
                    &image,
                    wire,
                    anchors,
                    coverage.as_ref(),
                    seed_jobs,
                    sources,
                    &selection.items[start..end],
                    functions[start],
                    output,
                    diags,
                    totals,
                ) {
                    break;
                }
            }
        } else {
            run_groups_parallel(
                config,
                program,
                &image,
                wire,
                sources,
                selection,
                &functions,
                &groups,
                workers,
                anchors,
                coverage.as_ref(),
                output,
                diags,
                totals,
            );
        }
    }
    if let Some(coverage) = &coverage {
        crate::coverage::write_report(
            image.file(),
            sources,
            &coverage.snapshot(),
            program,
            config,
            output,
            diags,
        );
    }
}

struct GroupResult {
    output_buf: Vec<u8>,
    diags: DiagBag,
    totals: TestTotals,
    ok: bool,
}

fn merge_group_totals(totals: &mut TestTotals, group: &TestTotals) {
    totals.passed += group.passed;
    totals.failed += group.failed;
    totals.stopped += group.stopped;
    totals.timed_out += group.timed_out;
    totals.failed_examples += group.failed_examples;
    totals.failed_tests += group.failed_tests;
    totals.stopped_tests += group.stopped_tests;
    totals.mutants.asked |= group.mutants.asked;
    totals.mutants.ran |= group.mutants.ran;
    totals.mutants.tried += group.mutants.tried;
    for (k, count) in group.mutants.killed.iter().enumerate() {
        totals.mutants.killed[k] += count;
    }
    totals.mutants.survived += group.mutants.survived;
    totals.mutants.dropped += group.mutants.dropped;
    totals.receipt.merge(&group.receipt);
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker pool needs the full test_program execution context"
)]
fn run_groups_parallel(
    config: &TestConfig,
    program: &CheckedProgram,
    image: &Image,
    wire: &[u8],
    sources: &SourceMap,
    selection: &TestSelection,
    functions: &[u32],
    groups: &[(usize, usize)],
    workers: usize,
    anchors: bool,
    coverage: Option<&CoverageCollector>,
    output: &mut dyn Write,
    diags: &mut DiagBag,
    totals: &mut TestTotals,
) {
    let next_group = AtomicUsize::new(0);
    let slots: Mutex<Vec<Option<GroupResult>>> =
        Mutex::new((0..groups.len()).map(|_| None).collect());
    let clock_mode = thread_clock_mode();

    let work_loop = |worker_image: &Image| loop {
        let idx = next_group.fetch_add(1, Ordering::Relaxed);
        if idx >= groups.len() {
            break;
        }
        let (start, end) = groups[idx];
        let mut output_buf = Vec::new();
        let mut group_diags = DiagBag::new();
        let mut group_totals = TestTotals::default();
        let seed_jobs = (config.jobs / workers).max(1);
        let ok = run_one(
            config,
            program,
            worker_image,
            wire,
            anchors,
            coverage,
            seed_jobs,
            sources,
            &selection.items[start..end],
            functions[start],
            &mut output_buf,
            &mut group_diags,
            &mut group_totals,
        );
        let result = GroupResult {
            output_buf,
            diags: group_diags,
            totals: group_totals,
            ok,
        };
        if let Ok(mut guard) = slots.lock() {
            guard[idx] = Some(result);
        }
    };

    std::thread::scope(|s| {
        for _ in 1..workers {
            let _ = std::thread::Builder::new()
                .name("mo-test-worker".to_string())
                .stack_size(MO_SOURCE_STACK_SIZE as usize)
                .spawn_scoped(s, || {
                    set_thread_clock_mode(clock_mode);
                    let Ok(bc_file) = load_bytecode(wire) else {
                        return;
                    };
                    let init = if anchors {
                        Image::init_bounded(bc_file, config.limits, MO_CLI_ANCHOR_INSTRUCTIONS)
                    } else {
                        Image::init(bc_file, config.limits)
                    };
                    let Ok(mut worker_image) = init else {
                        return;
                    };
                    if let Some(coverage) = coverage {
                        worker_image.enable_coverage(coverage.clone());
                    }
                    work_loop(&worker_image);
                });
        }
        work_loop(image);
    });

    let collected = match slots.into_inner() {
        Ok(v) => v,
        Err(poisoned) => poisoned.into_inner(),
    };
    for (idx, slot) in collected.into_iter().enumerate() {
        let first = &selection.items[groups[idx].0];
        let Some(result) = slot else {
            test_report_error(
                diags,
                "a check could not be run",
                first.span,
                Some(&first.name),
            );
            break;
        };
        if output.write_all(&result.output_buf).is_err() {
            test_report_error(
                diags,
                "test result could not be rendered or written completely",
                first.span,
                Some(&first.name),
            );
            break;
        }
        merge_group_totals(totals, &result.totals);
        for diag in result.diags.items() {
            let _ = diags.push(diag.clone());
        }
        if !result.ok {
            break;
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "matches C run_tests internal pipeline entry"
)]
fn run_tests_inner(
    config: &TestConfig,
    program: &CheckedProgram,
    sources: &SourceMap,
    selection: &TestSelection,
    output: &mut dyn Write,
    diags: &mut DiagBag,
    totals: &mut TestTotals,
    gated: Option<&mut GatedRun>,
) {
    if !promises_supported(program, selection, None, diags) {
        return;
    }
    let Some(lowered) = lower_test_services(program, Some(sources), diags) else {
        return;
    };
    if diags.has_any() {
        return;
    }
    let services_opt = (!lowered.services.items.is_empty()).then_some(&lowered.services);
    let Some(verified) =
        verify_program_services(&lowered.arena, &lowered.program, services_opt, diags)
    else {
        return;
    };
    let Some(instantiated) = instantiate_tests(selection, &lowered.promises, diags) else {
        return;
    };
    if !promises_supported(
        program,
        &instantiated,
        Some((&lowered.promises, &lowered.extra_types)),
        diags,
    ) {
        return;
    }
    let Some(wire) = compile_verified_services(verified, diags) else {
        return;
    };
    test_program(
        config,
        program,
        &instantiated,
        &wire,
        sources,
        output,
        diags,
        totals,
        gated,
    );
}

pub fn run_tests(
    config: &TestConfig,
    program: &CheckedProgram,
    sources: &SourceMap,
    selection: &TestSelection,
    output: &mut dyn Write,
    diags: &mut DiagBag,
    totals: &mut TestTotals,
) {
    run_tests_inner(
        config, program, sources, selection, output, diags, totals, None,
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "matches C mo_run_gated signature directly"
)]
pub fn run_gated(
    config: &TestConfig,
    program: &CheckedProgram,
    sources: &SourceMap,
    selection: &TestSelection,
    output: &mut dyn Write,
    diags: &mut DiagBag,
    totals: &mut TestTotals,
    run: &mut GatedRun,
) {
    let mut gated_cfg = config.clone();
    gated_cfg.gated = true;
    gated_cfg.first_failure = !run.shrink;
    run.started = false;
    run.start_steps = 0;
    run.start_entered.clear();
    run.ran = 0;
    run_tests_inner(
        &gated_cfg,
        program,
        sources,
        selection,
        output,
        diags,
        totals,
        Some(run),
    );
}
