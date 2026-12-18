use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::rc::Rc;

use mo_base::{DiagBag, SourceMap};
use mo_bytecode::{BytecodeFile, CaseShape};
use mo_check::{CheckedProgram, ServiceReply, check_statechart_view_entry};
use mo_codegen::compile_verified_services;
use mo_core::verify_program_services;
use mo_def::limits::{
    MO_LIMIT_SERVICE_WORK, MO_LIMIT_STATECHART_MAX_DEPTH, MO_LIMIT_STATECHART_MAX_STATES,
};
use mo_heap::Value;
use mo_heap::print::value_print_bounded;
use mo_heap::saved::{decode_value, encode_canonical_value, encode_value};
use mo_host::HostContext;
use mo_lower::{LowerOptions, lower_with_options};
use mo_vm::{ControlledOutcome, Image, Outcome, Process};

use crate::recovery::RECOVERY_EPOCH;
use crate::service_tests::service_function;

use super::inputs::{
    HarvestedScalars, format_mo_literal, generate_tool_candidates, harvest_scalars,
};
use super::project::{label_state_val, register_proj_label, render_mermaid};
use super::{
    StatechartEdge, StatechartNode, StatechartOptions, StatechartReport, StatechartStep,
    StatechartViolation,
};

const MO_TIME_MAX_US: i64 = 253_402_300_799_999_999;
const MAX_ADVANCE_TICKS: usize = 64;

struct CompiledJudge {
    function: u32,
    tool: Option<u32>,
    name: String,
    conditions: Vec<String>,
}

struct ConcreteNode {
    bytes: Rc<[u8]>,
    canon: Rc<[u8]>,
    now_us: i64,
    depth: u32,
    label: String,
    parent: Option<(usize, StatechartStep)>,
}

enum HandlerEval {
    Ok {
        after_state: Value,
        reply_cell: Value,
        reply_display: String,
    },
    Defect(String),
    WorkLimit,
}

struct StepJudgeInput<'a> {
    tool_idx: Option<u32>,
    before_state: &'a Value,
    after_state: &'a Value,
    now_us: i64,
    tool_args: &'a [Value],
    reply_cell: Option<&'a Value>,
}

struct SelectedActor {
    service_idx: usize,
    module_name: String,
    actor_name: String,
    module_file: Option<u32>,
}

struct CompiledActor {
    image: Image,
    view_fn: Option<u32>,
    judges: Vec<CompiledJudge>,
    timer_intervals: Vec<i64>,
    tool_reply_types: Vec<Option<u32>>,
}

struct JudgeFailure {
    promise_name: String,
    condition_line: u32,
    condition_text: Option<String>,
    detail: String,
}

struct StateViolationRecord {
    cur_idx: usize,
    cur_proj_id: String,
    after_bytes: Rc<[u8]>,
    next_now: i64,
    target_label: String,
    edge_label: String,
    step: StatechartStep,
    kind: &'static str,
    failure: JudgeFailure,
}

struct ExploreCtx<'a> {
    compiled: &'a CompiledActor,
    checked_svc: &'a mo_check::CheckedService,
    selected: &'a SelectedActor,
    opts: &'a StatechartOptions<'a>,
}

struct BfsState {
    concrete_nodes: Vec<ConcreteNode>,
    seen_states: HashMap<(Vec<u8>, i64), usize>,
    label_to_id: BTreeMap<String, String>,
    proj_nodes: Vec<StatechartNode>,
    edge_set: BTreeSet<(String, String, String)>,
    queue: VecDeque<usize>,
    transitions: usize,
    max_depth_reached: u32,
    truncated: bool,
    violation: Option<StatechartViolation>,
}

fn format_diags_summary(diags: &DiagBag, fallback: &str) -> String {
    let msgs: Vec<String> = diags
        .items()
        .iter()
        .take(3)
        .map(|d| d.message.as_str_lossy().into_owned())
        .collect();
    if msgs.is_empty() {
        fallback.to_string()
    } else {
        format!("{fallback}: {}", msgs.join("; "))
    }
}

fn select_actor(
    program: &CheckedProgram,
    requested: Option<&str>,
) -> Result<SelectedActor, String> {
    if program.services.is_empty() {
        return Err("no actor or durable actor found in FILE".to_string());
    }
    let describe = |idx: usize| -> SelectedActor {
        let svc = &program.services[idx];
        let loaded = program.modules.module(svc.module);
        let actor_name = program.interfaces.symbol(svc.actor_symbol).name.clone();
        SelectedActor {
            service_idx: idx,
            module_name: loaded.name.clone(),
            actor_name,
            module_file: Some(loaded.file),
        }
    };
    if let Some(want) = requested {
        let mut matches = Vec::new();
        for idx in 0..program.services.len() {
            let info = describe(idx);
            let qualified = format!("{}.{}", info.module_name, info.actor_name);
            if want == info.actor_name || want == qualified {
                matches.push(info);
            }
        }
        return match matches.len() {
            0 => {
                let names: Vec<String> = (0..program.services.len())
                    .map(|i| {
                        let d = describe(i);
                        format!("{}.{}", d.module_name, d.actor_name)
                    })
                    .collect();
                Err(format!(
                    "no actor named `{want}` (available: {})",
                    names.join(", ")
                ))
            }
            1 => Ok(matches.remove(0)),
            _ => Err(format!(
                "actor name `{want}` is ambiguous; qualify as Module.Actor"
            )),
        };
    }
    if program.services.len() == 1 {
        return Ok(describe(0));
    }
    let entry_indices: Vec<usize> = program
        .services
        .iter()
        .enumerate()
        .filter_map(|(i, s)| (s.module.0 == 0).then_some(i))
        .collect();
    if entry_indices.len() == 1 {
        return Ok(describe(entry_indices[0]));
    }
    let names: Vec<String> = (0..program.services.len())
        .map(|i| {
            let d = describe(i);
            format!("{}.{}", d.module_name, d.actor_name)
        })
        .collect();
    Err(format!(
        "multiple actors found; select one with --actor NAME (available: {})",
        names.join(", ")
    ))
}

fn collect_judges(
    program: &CheckedProgram,
    file: &BytecodeFile,
    service_idx: usize,
) -> Result<Vec<CompiledJudge>, String> {
    let checked_svc = &program.services[service_idx];
    let loaded = program.modules.module(checked_svc.module);
    if checked_svc.module.0 != 0 && (loaded.library || loaded.is_dependency()) {
        return Ok(Vec::new());
    }
    let mod_name = &loaded.name;
    let mut judges = Vec::with_capacity(checked_svc.promises.len());
    for promise in &checked_svc.promises {
        let Some(fn_idx) = service_function(file, mod_name, promise.spec.number, None) else {
            return Err("actor promise could not be bound to compiled bytecode".to_string());
        };
        let label = match promise.tool {
            None => format!("promise #{}", promise.spec.number),
            Some(tool_idx) => {
                let tool_name = file
                    .services
                    .get(service_idx)
                    .and_then(|s| s.tools.get(tool_idx as usize))
                    .map_or("call", |t| file.string(t.name));
                format!("promise on {tool_name}")
            }
        };
        let conditions = promise
            .spec
            .conditions
            .iter()
            .map(|c| String::from_utf8_lossy(&c.text.bytes).trim().to_string())
            .collect();
        judges.push(CompiledJudge {
            function: fn_idx,
            tool: promise.tool,
            name: label,
            conditions,
        });
    }
    Ok(judges)
}

fn compile_actor_image(
    program: &mut CheckedProgram,
    sources: &SourceMap,
    service_idx: usize,
    opts: &StatechartOptions<'_>,
) -> Result<CompiledActor, String> {
    let mut diags = DiagBag::default();
    let view_checked = match opts.view {
        Some(view_name) => Some(check_statechart_view_entry(
            program,
            service_idx,
            view_name.as_bytes(),
            &mut diags,
        )?),
        None => None,
    };
    let lower_opts = LowerOptions {
        promise_vacuity: false,
        collect_promises: true,
        include_services: true,
        query: view_checked,
        ..LowerOptions::default()
    };
    let Some(lowered) = lower_with_options(program, Some(sources), &lower_opts, &mut diags) else {
        return Err(format_diags_summary(
            &diags,
            "actor program could not be lowered for statechart",
        ));
    };
    if diags.has_any() {
        return Err(format_diags_summary(
            &diags,
            "actor program failed lowering for statechart",
        ));
    }
    let svcs = (!lowered.services.items.is_empty()).then_some(&lowered.services);
    let Some(verified) =
        verify_program_services(&lowered.arena, &lowered.program, svcs, &mut diags)
    else {
        return Err(format_diags_summary(
            &diags,
            "lowered Core check failed for statechart",
        ));
    };
    let Some(wire) = compile_verified_services(verified, &mut diags) else {
        return Err(format_diags_summary(
            &diags,
            "bytecode compilation failed for statechart",
        ));
    };
    let bc = mo_bytecode::load(&wire).map_err(|e| format!("bytecode load failed: {e}"))?;
    let image = Image::init(bc, opts.limits)
        .map_err(|boxed| format!("actor program init failed: {}", boxed.1.reason))?;
    let file = image.file();
    if service_idx >= file.services.len() {
        return Err("selected actor missing from compiled bytecode".to_string());
    }
    let svc = &file.services[service_idx];
    let judges = collect_judges(program, file, service_idx)?;
    let mut timer_intervals = Vec::with_capacity(svc.timers.len());
    for timer in &svc.timers {
        let mut tproc = Process::new(
            &image,
            opts.limits,
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let dur = match tproc.call(timer.interval, Vec::new()) {
            Outcome::Returned(v) => v.as_duration(),
            Outcome::Failed(d) | Outcome::Stopped(d) => {
                return Err(format!("actor timer interval failed: {}", d.reason));
            }
        };
        if dur <= 0 {
            return Err("actor timer interval must be positive".to_string());
        }
        timer_intervals.push(dur);
    }
    let tool_reply_types: Vec<Option<u32>> = svc
        .tools
        .iter()
        .enumerate()
        .map(|(t_idx, _)| {
            judges
                .iter()
                .find(|j| j.tool == Some(t_idx as u32))
                .and_then(|j| file.functions[j.function as usize].parameters.last())
                .map(|p| p.ty)
        })
        .collect();
    Ok(CompiledActor {
        image,
        view_fn: lowered.query_index,
        judges,
        timer_intervals,
        tool_reply_types,
    })
}

fn eval_call_handler(
    proc: &mut Process<'_>,
    file: &BytecodeFile,
    handler_fn: u32,
    reply_kind: ServiceReply,
    reply_ty_override: Option<u32>,
    args: Vec<Value>,
) -> HandlerEval {
    let mut remaining = MO_LIMIT_SERVICE_WORK + 1;
    let mut keep = || {
        if remaining == 0 {
            return false;
        }
        remaining -= 1;
        true
    };
    let before_state = args[0].clone();
    let hres_ty = file.functions[handler_fn as usize].result_type;
    match proc.call_controlled(handler_fn, args, Some(&mut keep), None) {
        ControlledOutcome::Returned(res) => match reply_kind {
            ServiceReply::ReadOnly => {
                let disp = value_print_bounded(&file.types, hres_ty, &res, true, 128)
                    .unwrap_or_else(|| "<value>".to_string());
                HandlerEval::Ok {
                    after_state: before_state,
                    reply_cell: res,
                    reply_display: disp,
                }
            }
            ServiceReply::Update => {
                let after = proc.heap().extract_field(&res, 0);
                let reply = proc.heap().extract_field(&res, 1);
                let rty = file.types.get(hres_ty).parameters[1];
                let disp = value_print_bounded(&file.types, rty, &reply, true, 128)
                    .unwrap_or_else(|| "<value>".to_string());
                HandlerEval::Ok {
                    after_state: after,
                    reply_cell: reply,
                    reply_display: disp,
                }
            }
            ServiceReply::ResultUpdate => {
                let tag = res.as_tag();
                let inner = match file.types.case_shape(hres_ty, tag) {
                    CaseShape::Empty => Value::Unit,
                    CaseShape::Inline | CaseShape::Ref | CaseShape::Boxed => proc
                        .heap()
                        .extract_case_field(&file.types, hres_ty, &res, tag, 0),
                };
                let (after, payload_val, payload_ty) = if tag == 0 {
                    let ok_tup_ty = file.types.get(hres_ty).cases[0].fields[0].ty;
                    let after = proc.heap().extract_field(&inner, 0);
                    let rep = proc.heap().extract_field(&inner, 1);
                    let rty = file.types.get(ok_tup_ty).parameters[1];
                    (after, rep, rty)
                } else {
                    let err_ty = file.types.get(hres_ty).cases[1].fields[0].ty;
                    (before_state, inner, err_ty)
                };
                let inner_disp =
                    value_print_bounded(&file.types, payload_ty, &payload_val, true, 120)
                        .unwrap_or_else(|| "<value>".to_string());
                let disp = if tag == 0 {
                    format!("Ok({inner_disp})")
                } else {
                    format!("Error({inner_disp})")
                };
                let reply_cell = if let Some(target_ty) = reply_ty_override {
                    match proc
                        .heap()
                        .make_case(&file.types, target_ty, tag, vec![payload_val])
                    {
                        Ok(v) => v,
                        Err(_) => {
                            return HandlerEval::Defect("out of memory building reply".to_string());
                        }
                    }
                } else {
                    payload_val
                };
                HandlerEval::Ok {
                    after_state: after,
                    reply_cell,
                    reply_display: disp,
                }
            }
        },
        ControlledOutcome::Cancelled => HandlerEval::WorkLimit,
        ControlledOutcome::Failed(d) | ControlledOutcome::Stopped(d) => {
            HandlerEval::Defect(d.reason)
        }
    }
}

fn check_judges_for_step(
    proc: &mut Process<'_>,
    judges: &[CompiledJudge],
    input: &StepJudgeInput<'_>,
) -> Option<JudgeFailure> {
    for judge in judges {
        let applies = match judge.tool {
            None => true,
            Some(t) => input.tool_idx == Some(t) && input.reply_cell.is_some(),
        };
        if !applies {
            continue;
        }
        let mut call_args = Vec::with_capacity(3 + input.tool_args.len() + 1);
        call_args.push(input.before_state.clone());
        call_args.push(input.after_state.clone());
        call_args.push(Value::Time(input.now_us));
        if judge.tool.is_some() {
            call_args.extend(input.tool_args.iter().cloned());
            if let Some(rc) = input.reply_cell {
                call_args.push(rc.clone());
            }
        }
        let mut remaining = MO_LIMIT_SERVICE_WORK + 1;
        let mut keep = || {
            if remaining == 0 {
                return false;
            }
            remaining -= 1;
            true
        };
        match proc.call_controlled(judge.function, call_args, Some(&mut keep), None) {
            ControlledOutcome::Returned(val) => {
                let ans = val.as_int();
                if ans > 0 {
                    let cond_idx = ans as u32;
                    let cond_text = judge.conditions.get((cond_idx - 1) as usize).cloned();
                    let detail = match &cond_text {
                        Some(t) => format!("{} failed: {t}", judge.name),
                        None => format!("{} failed at condition {cond_idx}", judge.name),
                    };
                    return Some(JudgeFailure {
                        promise_name: judge.name.clone(),
                        condition_line: cond_idx,
                        condition_text: cond_text,
                        detail,
                    });
                }
            }
            ControlledOutcome::Cancelled => {
                return Some(JudgeFailure {
                    promise_name: judge.name.clone(),
                    condition_line: 0,
                    condition_text: None,
                    detail: format!("{} exceeded work limit", judge.name),
                });
            }
            ControlledOutcome::Failed(d) | ControlledOutcome::Stopped(d) => {
                return Some(JudgeFailure {
                    promise_name: judge.name.clone(),
                    condition_line: 0,
                    condition_text: None,
                    detail: format!("{} stopped: {}", judge.name, d.reason),
                });
            }
        }
    }
    None
}

fn reconstruct_trace(
    nodes: &[ConcreteNode],
    mut idx: usize,
    final_step: Option<StatechartStep>,
) -> Vec<StatechartStep> {
    let mut rev = Vec::new();
    if let Some(step) = final_step {
        rev.push(step);
    }
    while let Some((parent_idx, ref step)) = nodes[idx].parent {
        rev.push(step.clone());
        idx = parent_idx;
    }
    rev.reverse();
    rev
}

fn mark_node_violated(proj_nodes: &mut [StatechartNode], node_id: &str) {
    for node in proj_nodes {
        if node.id == node_id {
            node.violated = true;
        }
    }
}

fn record_state_violation(bfs: &mut BfsState, rec: StateViolationRecord) {
    let next_depth = bfs.concrete_nodes[rec.cur_idx].depth + 1;
    let target_proj_id =
        register_proj_label(&rec.target_label, &mut bfs.label_to_id, &mut bfs.proj_nodes);
    bfs.edge_set
        .insert((rec.cur_proj_id, target_proj_id.clone(), rec.edge_label));
    mark_node_violated(&mut bfs.proj_nodes, &target_proj_id);
    let trace = reconstruct_trace(&bfs.concrete_nodes, rec.cur_idx, Some(rec.step.clone()));
    bfs.concrete_nodes.push(ConcreteNode {
        bytes: rec.after_bytes,
        canon: Rc::from([]),
        now_us: rec.next_now,
        depth: next_depth,
        label: rec.target_label,
        parent: Some((rec.cur_idx, rec.step)),
    });
    if next_depth > bfs.max_depth_reached {
        bfs.max_depth_reached = next_depth;
    }
    bfs.violation = Some(StatechartViolation {
        kind: rec.kind.to_string(),
        promise_name: Some(rec.failure.promise_name),
        condition_line: rec.failure.condition_line,
        condition_text: rec.failure.condition_text,
        detail: rec.failure.detail,
        violated_node: target_proj_id,
        trace,
    });
}

fn run_startup_ticks(
    compiled: &CompiledActor,
    service_idx: usize,
    init_state: &mut Value,
    init_proc: &mut Process<'_>,
) -> Result<Option<JudgeFailure>, String> {
    let file = compiled.image.file();
    let svc = &file.services[service_idx];
    for timer in &svc.timers {
        let before = init_state.clone();
        let mut remaining = MO_LIMIT_SERVICE_WORK + 1;
        let mut keep = || {
            if remaining == 0 {
                return false;
            }
            remaining -= 1;
            true
        };
        let after = match init_proc.call_controlled(
            timer.function,
            vec![before.clone(), Value::Time(RECOVERY_EPOCH)],
            Some(&mut keep),
            None,
        ) {
            ControlledOutcome::Returned(v) => v,
            ControlledOutcome::Cancelled => {
                return Err("actor startup timer exceeded work limit".to_string());
            }
            ControlledOutcome::Failed(d) | ControlledOutcome::Stopped(d) => {
                return Err(format!("actor startup timer failed: {}", d.reason));
            }
        };
        if let Some(viol) = check_judges_for_step(
            init_proc,
            &compiled.judges,
            &StepJudgeInput {
                tool_idx: None,
                before_state: &before,
                after_state: &after,
                now_us: RECOVERY_EPOCH,
                tool_args: &[],
                reply_cell: None,
            },
        ) {
            *init_state = after;
            return Ok(Some(viol));
        }
        *init_state = after;
    }
    Ok(None)
}

fn explore_calls_from(
    ctx: &ExploreCtx<'_>,
    cur_idx: usize,
    cur_proj_id: &str,
    scalars: &HarvestedScalars,
    bfs: &mut BfsState,
) -> Result<bool, String> {
    let compiled = ctx.compiled;
    let checked_svc = ctx.checked_svc;
    let selected = ctx.selected;
    let opts = ctx.opts;
    let file = compiled.image.file();
    let svc = &file.services[selected.service_idx];
    let cur_bytes = Rc::clone(&bfs.concrete_nodes[cur_idx].bytes);
    let cur_now = bfs.concrete_nodes[cur_idx].now_us;
    let cur_depth = bfs.concrete_nodes[cur_idx].depth;

    for (t_idx, tool) in svc.tools.iter().enumerate() {
        let tool_name = file.string(tool.name);
        if tool_name.starts_with('%') {
            continue;
        }
        let reply_kind = checked_svc.tools[t_idx].reply;
        let param_names: Vec<String> = tool
            .argument_names
            .iter()
            .map(|&n| file.string(n).to_string())
            .collect();
        let gen_proc = Process::new(
            &compiled.image,
            opts.limits,
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let candidates = generate_tool_candidates(
            file,
            gen_proc.heap(),
            tool_name,
            &tool.argument_types,
            scalars,
        );

        for cand_args in candidates {
            let mut encoded_args: Vec<Vec<u8>> = Vec::with_capacity(cand_args.len());
            let mut args_display = Vec::with_capacity(cand_args.len());
            let mut args_mo = Vec::with_capacity(cand_args.len());
            let mut encode_ok = true;
            for (&aty, aval) in tool.argument_types.iter().zip(cand_args.iter()) {
                let mut buf = Vec::new();
                if encode_value(&file.types, aty, aval, &mut buf).is_err() {
                    encode_ok = false;
                    break;
                }
                let Ok(mo_lit) = format_mo_literal(
                    &file.types,
                    gen_proc.heap(),
                    aty,
                    aval,
                    &selected.module_name,
                    0,
                ) else {
                    encode_ok = false;
                    break;
                };
                encoded_args.push(buf);
                args_display.push(
                    value_print_bounded(&file.types, aty, aval, true, 64)
                        .unwrap_or_else(|| "?".to_string()),
                );
                args_mo.push(mo_lit);
            }
            if !encode_ok {
                continue;
            }

            let mut step_proc = Process::new(
                &compiled.image,
                opts.limits,
                HostContext::stdio(Vec::new(), Vec::new()),
            );
            let Ok(before_val) =
                decode_value(step_proc.heap(), &file.types, svc.state_type, &cur_bytes)
            else {
                continue;
            };
            let mut decoded_tool_args = Vec::with_capacity(encoded_args.len());
            let mut decode_ok = true;
            for (&aty, raw) in tool.argument_types.iter().zip(encoded_args.iter()) {
                match decode_value(step_proc.heap(), &file.types, aty, raw) {
                    Ok(v) => decoded_tool_args.push(v),
                    Err(_) => {
                        decode_ok = false;
                        break;
                    }
                }
            }
            if !decode_ok {
                continue;
            }

            let mut call_args = Vec::with_capacity(2 + decoded_tool_args.len());
            call_args.push(before_val.clone());
            call_args.push(Value::Time(cur_now));
            call_args.extend(decoded_tool_args.iter().cloned());

            bfs.transitions += 1;
            let eval = eval_call_handler(
                &mut step_proc,
                file,
                tool.function,
                reply_kind,
                compiled.tool_reply_types[t_idx],
                call_args,
            );
            match eval {
                HandlerEval::Defect(reason) => {
                    let step = StatechartStep {
                        is_timer: false,
                        name: tool_name.to_string(),
                        args_display,
                        args_mo,
                        param_names: param_names.clone(),
                        duration_us: 0,
                        now_us: cur_now,
                        reply_display: None,
                        handler_failed: true,
                    };
                    mark_node_violated(&mut bfs.proj_nodes, cur_proj_id);
                    bfs.max_depth_reached = bfs.max_depth_reached.max(cur_depth + 1);
                    bfs.violation = Some(StatechartViolation {
                        kind: "handler_defect".to_string(),
                        promise_name: None,
                        condition_line: 0,
                        condition_text: None,
                        detail: format!("call `{tool_name}` failed: {reason}"),
                        violated_node: cur_proj_id.to_string(),
                        trace: reconstruct_trace(&bfs.concrete_nodes, cur_idx, Some(step)),
                    });
                    return Ok(true);
                }
                HandlerEval::WorkLimit => {
                    let step = StatechartStep {
                        is_timer: false,
                        name: tool_name.to_string(),
                        args_display,
                        args_mo,
                        param_names: param_names.clone(),
                        duration_us: 0,
                        now_us: cur_now,
                        reply_display: None,
                        handler_failed: true,
                    };
                    mark_node_violated(&mut bfs.proj_nodes, cur_proj_id);
                    bfs.max_depth_reached = bfs.max_depth_reached.max(cur_depth + 1);
                    bfs.violation = Some(StatechartViolation {
                        kind: "work_limit".to_string(),
                        promise_name: None,
                        condition_line: 0,
                        condition_text: None,
                        detail: format!("call `{tool_name}` exceeded work limit"),
                        violated_node: cur_proj_id.to_string(),
                        trace: reconstruct_trace(&bfs.concrete_nodes, cur_idx, Some(step)),
                    });
                    return Ok(true);
                }
                HandlerEval::Ok {
                    after_state,
                    reply_cell,
                    reply_display,
                } => {
                    let mut after_bytes = Vec::new();
                    if let Err(err) =
                        encode_value(&file.types, svc.state_type, &after_state, &mut after_bytes)
                    {
                        let step = StatechartStep {
                            is_timer: false,
                            name: tool_name.to_string(),
                            args_display,
                            args_mo,
                            param_names: param_names.clone(),
                            duration_us: 0,
                            now_us: cur_now,
                            reply_display: Some(reply_display),
                            handler_failed: true,
                        };
                        mark_node_violated(&mut bfs.proj_nodes, cur_proj_id);
                        bfs.max_depth_reached = bfs.max_depth_reached.max(cur_depth + 1);
                        bfs.violation = Some(StatechartViolation {
                            kind: "state_encoding".to_string(),
                            promise_name: None,
                            condition_line: 0,
                            condition_text: None,
                            detail: format!(
                                "call `{tool_name}` produced non-persistable state: {}",
                                err.refusal_message()
                            ),
                            violated_node: cur_proj_id.to_string(),
                            trace: reconstruct_trace(&bfs.concrete_nodes, cur_idx, Some(step)),
                        });
                        return Ok(true);
                    }
                    let Ok(canon) =
                        encode_canonical_value(&file.types, svc.state_type, &after_state, false)
                    else {
                        continue;
                    };
                    let after_rc: Rc<[u8]> = after_bytes.into();
                    let step = StatechartStep {
                        is_timer: false,
                        name: tool_name.to_string(),
                        args_display,
                        args_mo,
                        param_names: param_names.clone(),
                        duration_us: 0,
                        now_us: cur_now,
                        reply_display: Some(reply_display),
                        handler_failed: false,
                    };
                    if let Some(failure) = check_judges_for_step(
                        &mut step_proc,
                        &compiled.judges,
                        &StepJudgeInput {
                            tool_idx: Some(t_idx as u32),
                            before_state: &before_val,
                            after_state: &after_state,
                            now_us: cur_now,
                            tool_args: &decoded_tool_args,
                            reply_cell: Some(&reply_cell),
                        },
                    ) {
                        let target_label = label_state_val(
                            &compiled.image,
                            opts.limits,
                            step_proc.heap(),
                            svc.state_type,
                            &after_state,
                            &after_rc,
                            compiled.view_fn,
                        )?;
                        record_state_violation(
                            bfs,
                            StateViolationRecord {
                                cur_idx,
                                cur_proj_id: cur_proj_id.to_string(),
                                after_bytes: after_rc,
                                next_now: cur_now,
                                target_label,
                                edge_label: format!("{tool_name} [VIOLATED]"),
                                step,
                                kind: "promise",
                                failure,
                            },
                        );
                        return Ok(true);
                    }

                    let seen_key = (canon.bytes.clone(), cur_now);
                    if let Some(&existing_idx) = bfs.seen_states.get(&seen_key) {
                        let target_label = &bfs.concrete_nodes[existing_idx].label;
                        if let Some(target_proj_id) = bfs.label_to_id.get(target_label) {
                            bfs.edge_set.insert((
                                cur_proj_id.to_string(),
                                target_proj_id.clone(),
                                tool_name.to_string(),
                            ));
                        }
                    } else if bfs.concrete_nodes.len() >= opts.max_states as usize {
                        bfs.truncated = true;
                    } else {
                        let target_label = label_state_val(
                            &compiled.image,
                            opts.limits,
                            step_proc.heap(),
                            svc.state_type,
                            &after_state,
                            &after_rc,
                            compiled.view_fn,
                        )?;
                        let target_proj_id = register_proj_label(
                            &target_label,
                            &mut bfs.label_to_id,
                            &mut bfs.proj_nodes,
                        );
                        bfs.edge_set.insert((
                            cur_proj_id.to_string(),
                            target_proj_id,
                            tool_name.to_string(),
                        ));
                        let new_idx = bfs.concrete_nodes.len();
                        let canon_rc: Rc<[u8]> = canon.bytes.clone().into();
                        bfs.seen_states.insert(seen_key, new_idx);
                        bfs.concrete_nodes.push(ConcreteNode {
                            bytes: after_rc,
                            canon: canon_rc,
                            now_us: cur_now,
                            depth: cur_depth + 1,
                            label: target_label,
                            parent: Some((cur_idx, step)),
                        });
                        bfs.queue.push_back(new_idx);
                    }
                }
            }
        }
    }
    Ok(false)
}

fn collect_advance_durations(
    cur_now: i64,
    timer_intervals: &[i64],
    scalars: &HarvestedScalars,
) -> Vec<(i64, String)> {
    let mut out: Vec<(i64, String)> = Vec::new();
    let mut seen = BTreeSet::new();
    for &interval in timer_intervals {
        if i128::from(cur_now) + i128::from(interval) <= i128::from(MO_TIME_MAX_US)
            && seen.insert(interval)
        {
            out.push((interval, String::new()));
        }
        for &ft in &scalars.future_times {
            let delta = i128::from(ft) - i128::from(cur_now);
            if delta <= i128::from(interval) {
                continue;
            }
            let iv = i128::from(interval);
            let mut ticks = (delta + iv - 1) / iv;
            if delta % iv == 0 {
                ticks += 1;
            }
            if ticks <= 0 || ticks > MAX_ADVANCE_TICKS as i128 {
                continue;
            }
            let jumped = ticks * iv;
            if let Ok(j_i64) = i64::try_from(jumped)
                && i128::from(cur_now) + jumped <= i128::from(MO_TIME_MAX_US)
                && seen.insert(j_i64)
            {
                out.push((j_i64, String::new()));
            }
        }
    }
    out
}

fn explore_timers_from(
    ctx: &ExploreCtx<'_>,
    cur_idx: usize,
    cur_proj_id: &str,
    scalars: &HarvestedScalars,
    bfs: &mut BfsState,
) -> Result<bool, String> {
    let compiled = ctx.compiled;
    let selected = ctx.selected;
    let opts = ctx.opts;
    let file = compiled.image.file();
    let svc = &file.services[selected.service_idx];
    let cur_bytes = Rc::clone(&bfs.concrete_nodes[cur_idx].bytes);
    let cur_canon = Rc::clone(&bfs.concrete_nodes[cur_idx].canon);
    let cur_now = bfs.concrete_nodes[cur_idx].now_us;
    let cur_depth = bfs.concrete_nodes[cur_idx].depth;
    if svc.timers.is_empty() {
        for &ft in &scalars.future_times {
            let next_target = ft.saturating_add(1).min(MO_TIME_MAX_US);
            if next_target <= cur_now {
                continue;
            }
            let dur = next_target - cur_now;
            let seen_key = (cur_canon.as_ref().to_vec(), next_target);
            let edge_label = "advance".to_string();
            if let Some(&existing_idx) = bfs.seen_states.get(&seen_key) {
                let target_label = &bfs.concrete_nodes[existing_idx].label;
                if let Some(target_proj_id) = bfs.label_to_id.get(target_label) {
                    bfs.edge_set.insert((
                        cur_proj_id.to_string(),
                        target_proj_id.clone(),
                        edge_label,
                    ));
                }
            } else if bfs.concrete_nodes.len() >= opts.max_states as usize {
                bfs.truncated = true;
            } else {
                let step = StatechartStep {
                    is_timer: true,
                    name: "clock".to_string(),
                    args_display: Vec::new(),
                    args_mo: Vec::new(),
                    param_names: Vec::new(),
                    duration_us: dur,
                    now_us: next_target,
                    reply_display: None,
                    handler_failed: false,
                };
                let target_label = bfs.concrete_nodes[cur_idx].label.clone();
                let target_proj_id =
                    register_proj_label(&target_label, &mut bfs.label_to_id, &mut bfs.proj_nodes);
                bfs.edge_set
                    .insert((cur_proj_id.to_string(), target_proj_id, edge_label));
                let new_idx = bfs.concrete_nodes.len();
                bfs.seen_states.insert(seen_key, new_idx);
                bfs.concrete_nodes.push(ConcreteNode {
                    bytes: Rc::clone(&cur_bytes),
                    canon: Rc::clone(&cur_canon),
                    now_us: next_target,
                    depth: cur_depth + 1,
                    label: target_label,
                    parent: Some((cur_idx, step)),
                });
                bfs.queue.push_back(new_idx);
            }
        }
        return Ok(false);
    }
    let durations = collect_advance_durations(cur_now, &compiled.timer_intervals, scalars);

    for (dur, _) in durations {
        let next_target = cur_now + dur;
        let mut schedule: Vec<(i64, usize)> = Vec::new();
        for (tm_idx, &iv) in compiled.timer_intervals.iter().enumerate() {
            let mut t = i128::from(cur_now) + i128::from(iv);
            let end = i128::from(next_target);
            while t <= end && schedule.len() < MAX_ADVANCE_TICKS {
                schedule.push((t as i64, tm_idx));
                t += i128::from(iv);
            }
        }
        schedule.sort_by_key(|&(t, idx)| (t, idx));
        if schedule.is_empty() {
            continue;
        }

        let mut step_proc = Process::new(
            &compiled.image,
            opts.limits,
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let Ok(mut state_val) =
            decode_value(step_proc.heap(), &file.types, svc.state_type, &cur_bytes)
        else {
            continue;
        };

        let mut last_timer_name = String::new();
        let mut fired_now = cur_now;
        for (tick_now, tm_idx) in schedule {
            let timer = &svc.timers[tm_idx];
            let fn_full = file.function_name(timer.function);
            last_timer_name = fn_full.rsplit('.').next().unwrap_or(fn_full).to_string();
            fired_now = tick_now;
            bfs.transitions += 1;
            let before_tick = state_val.clone();
            let mut remaining = MO_LIMIT_SERVICE_WORK + 1;
            let mut keep = || {
                if remaining == 0 {
                    return false;
                }
                remaining -= 1;
                true
            };
            let after_tick = match step_proc.call_controlled(
                timer.function,
                vec![before_tick.clone(), Value::Time(tick_now)],
                Some(&mut keep),
                None,
            ) {
                ControlledOutcome::Returned(v) => v,
                ControlledOutcome::Cancelled => {
                    let step = StatechartStep {
                        is_timer: true,
                        name: last_timer_name.clone(),
                        args_display: Vec::new(),
                        args_mo: Vec::new(),
                        param_names: Vec::new(),
                        duration_us: tick_now - cur_now,
                        now_us: tick_now,
                        reply_display: None,
                        handler_failed: true,
                    };
                    mark_node_violated(&mut bfs.proj_nodes, cur_proj_id);
                    bfs.max_depth_reached = bfs.max_depth_reached.max(cur_depth + 1);
                    bfs.violation = Some(StatechartViolation {
                        kind: "work_limit".to_string(),
                        promise_name: None,
                        condition_line: 0,
                        condition_text: None,
                        detail: format!("timer `{last_timer_name}` exceeded work limit"),
                        violated_node: cur_proj_id.to_string(),
                        trace: reconstruct_trace(&bfs.concrete_nodes, cur_idx, Some(step)),
                    });
                    return Ok(true);
                }
                ControlledOutcome::Failed(d) | ControlledOutcome::Stopped(d) => {
                    let step = StatechartStep {
                        is_timer: true,
                        name: last_timer_name.clone(),
                        args_display: Vec::new(),
                        args_mo: Vec::new(),
                        param_names: Vec::new(),
                        duration_us: tick_now - cur_now,
                        now_us: tick_now,
                        reply_display: None,
                        handler_failed: true,
                    };
                    mark_node_violated(&mut bfs.proj_nodes, cur_proj_id);
                    bfs.max_depth_reached = bfs.max_depth_reached.max(cur_depth + 1);
                    bfs.violation = Some(StatechartViolation {
                        kind: "handler_defect".to_string(),
                        promise_name: None,
                        condition_line: 0,
                        condition_text: None,
                        detail: format!("timer `{last_timer_name}` failed: {}", d.reason),
                        violated_node: cur_proj_id.to_string(),
                        trace: reconstruct_trace(&bfs.concrete_nodes, cur_idx, Some(step)),
                    });
                    return Ok(true);
                }
            };
            let mut tick_bytes = Vec::new();
            if let Err(err) =
                encode_value(&file.types, svc.state_type, &after_tick, &mut tick_bytes)
            {
                let step = StatechartStep {
                    is_timer: true,
                    name: last_timer_name.clone(),
                    args_display: Vec::new(),
                    args_mo: Vec::new(),
                    param_names: Vec::new(),
                    duration_us: tick_now - cur_now,
                    now_us: tick_now,
                    reply_display: None,
                    handler_failed: true,
                };
                mark_node_violated(&mut bfs.proj_nodes, cur_proj_id);
                bfs.max_depth_reached = bfs.max_depth_reached.max(cur_depth + 1);
                bfs.violation = Some(StatechartViolation {
                    kind: "state_encoding".to_string(),
                    promise_name: None,
                    condition_line: 0,
                    condition_text: None,
                    detail: format!(
                        "timer `{last_timer_name}` produced non-persistable state: {}",
                        err.refusal_message()
                    ),
                    violated_node: cur_proj_id.to_string(),
                    trace: reconstruct_trace(&bfs.concrete_nodes, cur_idx, Some(step)),
                });
                return Ok(true);
            }
            if let Some(failure) = check_judges_for_step(
                &mut step_proc,
                &compiled.judges,
                &StepJudgeInput {
                    tool_idx: None,
                    before_state: &before_tick,
                    after_state: &after_tick,
                    now_us: tick_now,
                    tool_args: &[],
                    reply_cell: None,
                },
            ) {
                let after_rc: Rc<[u8]> = tick_bytes.into();
                let target_label = label_state_val(
                    &compiled.image,
                    opts.limits,
                    step_proc.heap(),
                    svc.state_type,
                    &after_tick,
                    &after_rc,
                    compiled.view_fn,
                )?;
                let step = StatechartStep {
                    is_timer: true,
                    name: last_timer_name.clone(),
                    args_display: Vec::new(),
                    args_mo: Vec::new(),
                    param_names: Vec::new(),
                    duration_us: tick_now - cur_now,
                    now_us: tick_now,
                    reply_display: None,
                    handler_failed: false,
                };
                record_state_violation(
                    bfs,
                    StateViolationRecord {
                        cur_idx,
                        cur_proj_id: cur_proj_id.to_string(),
                        after_bytes: after_rc,
                        next_now: tick_now,
                        target_label,
                        edge_label: format!("every {last_timer_name} [VIOLATED]"),
                        step,
                        kind: "promise",
                        failure,
                    },
                );
                return Ok(true);
            }
            state_val = after_tick;
        }

        let mut after_bytes = Vec::new();
        if encode_value(&file.types, svc.state_type, &state_val, &mut after_bytes).is_err() {
            continue;
        }
        let Ok(canon) = encode_canonical_value(&file.types, svc.state_type, &state_val, false)
        else {
            continue;
        };
        let after_rc: Rc<[u8]> = after_bytes.into();
        let step = StatechartStep {
            is_timer: true,
            name: last_timer_name.clone(),
            args_display: Vec::new(),
            args_mo: Vec::new(),
            param_names: Vec::new(),
            duration_us: dur,
            now_us: fired_now,
            reply_display: None,
            handler_failed: false,
        };
        let edge_label = format!("every {last_timer_name}");
        let state_unchanged = canon.bytes.as_slice() == cur_canon.as_ref();
        let crossed_deadline = scalars
            .future_times
            .iter()
            .any(|&ft| ft > cur_now && ft <= next_target);
        if state_unchanged && !crossed_deadline && cur_now != RECOVERY_EPOCH {
            bfs.edge_set
                .insert((cur_proj_id.to_string(), cur_proj_id.to_string(), edge_label));
            continue;
        }
        let seen_key = (canon.bytes.clone(), next_target);
        if let Some(&existing_idx) = bfs.seen_states.get(&seen_key) {
            let target_label = &bfs.concrete_nodes[existing_idx].label;
            if let Some(target_proj_id) = bfs.label_to_id.get(target_label) {
                bfs.edge_set
                    .insert((cur_proj_id.to_string(), target_proj_id.clone(), edge_label));
            }
        } else if bfs.concrete_nodes.len() >= opts.max_states as usize {
            bfs.truncated = true;
        } else {
            let target_label = label_state_val(
                &compiled.image,
                opts.limits,
                step_proc.heap(),
                svc.state_type,
                &state_val,
                &after_rc,
                compiled.view_fn,
            )?;
            let target_proj_id =
                register_proj_label(&target_label, &mut bfs.label_to_id, &mut bfs.proj_nodes);
            bfs.edge_set
                .insert((cur_proj_id.to_string(), target_proj_id, edge_label));
            let new_idx = bfs.concrete_nodes.len();
            let canon_rc: Rc<[u8]> = canon.bytes.into();
            bfs.seen_states.insert(seen_key, new_idx);
            bfs.concrete_nodes.push(ConcreteNode {
                bytes: after_rc,
                canon: canon_rc,
                now_us: next_target,
                depth: cur_depth + 1,
                label: target_label,
                parent: Some((cur_idx, step)),
            });
            bfs.queue.push_back(new_idx);
        }
    }
    Ok(false)
}

pub fn explore_statechart(
    program: &mut CheckedProgram,
    sources: &SourceMap,
    opts: &StatechartOptions<'_>,
) -> Result<StatechartReport, String> {
    if opts.max_states == 0 || u64::from(opts.max_states) > MO_LIMIT_STATECHART_MAX_STATES {
        return Err(format!(
            "--max-states must be between 1 and {MO_LIMIT_STATECHART_MAX_STATES}"
        ));
    }
    if opts.max_depth == 0 || u64::from(opts.max_depth) > MO_LIMIT_STATECHART_MAX_DEPTH {
        return Err(format!(
            "--max-depth must be between 1 and {MO_LIMIT_STATECHART_MAX_DEPTH}"
        ));
    }
    let selected = select_actor(program, opts.actor)?;
    let compiled = compile_actor_image(program, sources, selected.service_idx, opts)?;
    let file = compiled.image.file();
    let svc = &file.services[selected.service_idx];
    let checked_svc = &program.services[selected.service_idx];

    let mut init_proc = Process::new(
        &compiled.image,
        opts.limits,
        HostContext::stdio(Vec::new(), Vec::new()),
    );
    let mut init_state = match init_proc.call(svc.start, Vec::new()) {
        Outcome::Returned(v) => v,
        Outcome::Failed(d) | Outcome::Stopped(d) => {
            return Err(format!("actor initial state failed: {}", d.reason));
        }
    };
    let startup_violation = run_startup_ticks(
        &compiled,
        selected.service_idx,
        &mut init_state,
        &mut init_proc,
    )?;

    let mut init_bytes = Vec::new();
    encode_value(&file.types, svc.state_type, &init_state, &mut init_bytes).map_err(|e| {
        format!(
            "initial actor state cannot be encoded: {}",
            e.refusal_message()
        )
    })?;
    let init_canon = encode_canonical_value(&file.types, svc.state_type, &init_state, false)
        .map_err(|e| {
            format!(
                "initial actor state cannot be canonically encoded: {}",
                e.refusal_message()
            )
        })?;
    let init_rc: Rc<[u8]> = init_bytes.into();
    let init_label = label_state_val(
        &compiled.image,
        opts.limits,
        init_proc.heap(),
        svc.state_type,
        &init_state,
        &init_rc,
        compiled.view_fn,
    )?;

    let init_canon_rc: Rc<[u8]> = init_canon.bytes.clone().into();
    let mut bfs = BfsState {
        concrete_nodes: vec![ConcreteNode {
            bytes: init_rc,
            canon: init_canon_rc,
            now_us: RECOVERY_EPOCH,
            depth: 0,
            label: init_label.clone(),
            parent: None,
        }],
        seen_states: HashMap::new(),
        label_to_id: BTreeMap::new(),
        proj_nodes: Vec::new(),
        edge_set: BTreeSet::new(),
        queue: VecDeque::new(),
        transitions: 0,
        max_depth_reached: 0,
        truncated: false,
        violation: None,
    };
    bfs.seen_states
        .insert((init_canon.bytes, RECOVERY_EPOCH), 0);
    let init_proj_id = register_proj_label(&init_label, &mut bfs.label_to_id, &mut bfs.proj_nodes);

    if let Some(failure) = startup_violation {
        mark_node_violated(&mut bfs.proj_nodes, &init_proj_id);
        bfs.violation = Some(StatechartViolation {
            kind: "promise".to_string(),
            promise_name: Some(failure.promise_name),
            condition_line: failure.condition_line,
            condition_text: failure.condition_text,
            detail: failure.detail,
            violated_node: init_proj_id,
            trace: Vec::new(),
        });
    } else {
        bfs.queue.push_back(0);
    }

    let ctx = ExploreCtx {
        compiled: &compiled,
        checked_svc,
        selected: &selected,
        opts,
    };

    let has_actions = svc
        .tools
        .iter()
        .any(|t| !file.string(t.name).starts_with('%'))
        || !svc.timers.is_empty();

    while let Some(cur_idx) = bfs.queue.pop_front() {
        let cur_depth = bfs.concrete_nodes[cur_idx].depth;
        if cur_depth > bfs.max_depth_reached {
            bfs.max_depth_reached = cur_depth;
        }
        if cur_depth >= opts.max_depth {
            if has_actions {
                bfs.truncated = true;
            }
            continue;
        }
        let cur_proj_id = bfs
            .label_to_id
            .get(&bfs.concrete_nodes[cur_idx].label)
            .cloned()
            .unwrap_or_else(|| "S0".to_string());

        let harvest_proc = Process::new(
            &compiled.image,
            opts.limits,
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let mut scalars = HarvestedScalars {
            ints: Vec::new(),
            texts: Vec::new(),
            future_times: Vec::new(),
        };
        if let Ok(cur_val) = decode_value(
            harvest_proc.heap(),
            &file.types,
            svc.state_type,
            &bfs.concrete_nodes[cur_idx].bytes,
        ) {
            harvest_scalars(
                &file.types,
                harvest_proc.heap(),
                svc.state_type,
                &cur_val,
                bfs.concrete_nodes[cur_idx].now_us,
                0,
                &mut scalars,
            );
        }

        if explore_calls_from(&ctx, cur_idx, &cur_proj_id, &scalars, &mut bfs)? {
            break;
        }
        if explore_timers_from(&ctx, cur_idx, &cur_proj_id, &scalars, &mut bfs)? {
            break;
        }
    }

    let deepest_idx = bfs
        .concrete_nodes
        .iter()
        .enumerate()
        .max_by_key(|(_, n)| n.depth)
        .map_or(0, |(i, _)| i);
    let representative_trace = reconstruct_trace(&bfs.concrete_nodes, deepest_idx, None);
    let edges: Vec<StatechartEdge> = bfs
        .edge_set
        .into_iter()
        .map(|(from, to, label)| StatechartEdge { from, to, label })
        .collect();
    let mermaid = render_mermaid(&bfs.proj_nodes, &edges, bfs.violation.is_some());

    Ok(StatechartReport {
        actor_name: selected.actor_name,
        module_name: selected.module_name,
        module_file: selected.module_file,
        concrete_states: bfs.concrete_nodes.len(),
        projected_states: bfs.proj_nodes.len(),
        transitions: bfs.transitions,
        max_depth_reached: bfs.max_depth_reached,
        truncated: bfs.truncated,
        nodes: bfs.proj_nodes,
        edges,
        violation: bfs.violation,
        representative_trace,
        mermaid,
    })
}
