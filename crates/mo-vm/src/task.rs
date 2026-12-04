use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;

use mo_bytecode::types::TypeTable;
use mo_bytecode::{BytecodeFile, Capability, LayoutKind, TypeKind};
use mo_def::limits::MO_LIMIT_TASK_WORKERS;
use mo_heap::saved::{decode_value, encode_value_charged};
use mo_heap::{Heap, HeapBudget, HeapObj, Value};
use mo_host::trace::TraceRecorder;
use mo_host::{HostContext, WorkerCapability, WorkerHost};

use crate::{
    ControlledOutcome, Defect, ExecCtx, Globals, Image, Limits, RegState, VmStack,
    frame_size_bytes, host_error_to_defect, oom_defect,
};

type TaskResult = Result<Value, Box<ControlledOutcome>>;

static WORKERS: AtomicUsize = AtomicUsize::new(0);

struct Permits(usize);

impl Permits {
    fn reserve(wanted: usize) -> Self {
        let maximum = MO_LIMIT_TASK_WORKERS as usize;
        let previous = WORKERS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                Some(used + wanted.min(maximum - used))
            })
            .unwrap_or(maximum);
        Self(wanted.min(maximum - previous))
    }
}

impl Drop for Permits {
    fn drop(&mut self) {
        WORKERS.fetch_sub(self.0, Ordering::AcqRel);
    }
}

struct SavedValue {
    bytes: mo_heap::ChargedBytes,
    ty: u32,
}

impl SavedValue {
    fn new(heap: &Heap, types: &TypeTable, ty: u32, value: &Value) -> Option<Self> {
        let bytes = encode_value_charged(heap, types, ty, value).ok()?;
        Some(Self { bytes, ty })
    }

    fn restore(&self, heap: &Heap, types: &TypeTable) -> Option<Value> {
        decode_value(heap, types, self.ty, self.bytes.as_slice()).ok()
    }
}

enum Seed {
    Value(SavedValue),
    Closure {
        layout: u32,
        function: u32,
        captures: Vec<Seed>,
    },
    Capability(WorkerCapability),
    Actor(crate::simulation::WorkerActor),
}

impl Seed {
    fn snapshot(
        heap: &Heap,
        file: &BytecodeFile,
        host: &mut HostContext,
        ty: u32,
        value: &Value,
    ) -> Option<Self> {
        match file.types.get(ty).kind {
            TypeKind::Function => {
                let HeapObj::Closure {
                    layout,
                    function,
                    captures,
                } = value.as_heap_ref().obj()
                else {
                    return None;
                };
                let capture_types = &file.functions[*function as usize].capture_types;
                let captures = captures
                    .iter()
                    .zip(capture_types)
                    .map(|(value, &ty)| Self::snapshot(heap, file, host, ty, value))
                    .collect::<Option<_>>()?;
                Some(Self::Closure {
                    layout: *layout,
                    function: *function,
                    captures,
                })
            }
            TypeKind::Capability if value.as_capability().kind == Capability::Simulation => {
                crate::simulation::worker_actor(value).map(Self::Actor)
            }
            TypeKind::Capability => host.fork_worker_capability(value).map(Self::Capability),
            _ => SavedValue::new(heap, &file.types, ty, value).map(Self::Value),
        }
    }

    fn restore(&self, heap: &Heap, types: &TypeTable, host: &mut HostContext) -> Option<Value> {
        match self {
            Self::Value(saved) => saved.restore(heap, types),
            Self::Closure {
                layout,
                function,
                captures,
            } => {
                let captures = captures
                    .iter()
                    .map(|seed| seed.restore(heap, types, host))
                    .collect::<Option<_>>()?;
                heap.alloc_closure(*layout, *function, captures).ok()
            }
            Self::Capability(seed) => seed.restore(host, heap, types).ok(),
            Self::Actor(actor) => actor.restore(heap).ok(),
        }
    }
}

pub(crate) struct WorkerImageSeed {
    constants: Vec<Seed>,
    globals: Vec<Option<Seed>>,
    host: WorkerHost,
    hash_key: [u64; 2],
}

impl Image {
    pub(crate) fn fork_worker_seed(ctx: &mut ExecCtx<'_, '_, '_>) -> Option<WorkerImageSeed> {
        let mut constants = Vec::with_capacity(ctx.constants.len());
        for (value, constant) in ctx.constants.iter().zip(&ctx.file.constants) {
            constants.push(Seed::snapshot(
                ctx.heap,
                ctx.file,
                ctx.host,
                constant.ty,
                value,
            )?);
        }
        let mut globals = Vec::with_capacity(ctx.file.globals.len());
        for (value, global) in ctx.globals.as_slice().iter().zip(&ctx.file.globals) {
            globals.push(match value {
                Some(value) => Some(Seed::snapshot(
                    ctx.heap, ctx.file, ctx.host, global.ty, value,
                )?),
                None => None,
            });
        }
        Some(WorkerImageSeed {
            constants,
            globals,
            host: ctx.host.fork_worker_host()?,
            hash_key: ctx.heap.hash_key(),
        })
    }
}

struct Job {
    closure: Value,
    args: Vec<Value>,
}

struct WorkerJob {
    closure: Seed,
    args: Vec<Seed>,
}

impl WorkerJob {
    fn snapshot(job: &Job, ctx: &mut ExecCtx<'_, '_, '_>) -> Option<Self> {
        let HeapObj::Closure {
            layout,
            function,
            captures,
        } = job.closure.as_heap_ref().obj()
        else {
            return None;
        };
        let function_def = &ctx.file.functions[*function as usize];
        let args = job
            .args
            .iter()
            .zip(&function_def.parameters)
            .map(|(value, param)| Seed::snapshot(ctx.heap, ctx.file, ctx.host, param.ty, value))
            .collect::<Option<_>>()?;
        let captures = captures
            .iter()
            .zip(&function_def.capture_types)
            .map(|(value, &ty)| Seed::snapshot(ctx.heap, ctx.file, ctx.host, ty, value))
            .collect::<Option<_>>()?;
        Some(Self {
            closure: Seed::Closure {
                layout: *layout,
                function: *function,
                captures,
            },
            args,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Task {
    All,
    Both,
    Race,
    Map,
}

impl Task {
    pub(crate) fn called(file: &BytecodeFile, index: u32) -> Option<Self> {
        let function = &file.functions[index as usize];
        let (_, specialized) = file.string(function.name).split_once("::")?;
        let (name, _) = specialized.strip_prefix("Task.")?.split_once('(')?;
        let origin = file.debug.get(index as usize)?.file;
        let path = file.files.get(origin as usize)?;
        if path != b"task.mo" && !path.ends_with(b"/task.mo") {
            return None;
        }
        let task = match name {
            "all" => Some(Self::All),
            "both" => Some(Self::Both),
            "race" => Some(Self::Race),
            "map_bounded" => Some(Self::Map),
            _ => None,
        }?;
        task.has_signature(&file.types, function).then_some(task)
    }

    fn has_signature(self, types: &TypeTable, function: &mo_bytecode::FunctionDef) -> bool {
        let list_item = |ty| {
            let definition = types.get(ty);
            match (definition.kind, definition.parameters.as_slice()) {
                (TypeKind::List, [item]) => Some(*item),
                _ => None,
            }
        };
        let callback = |ty, inputs: &[u32], output| {
            let definition = types.get(ty);
            definition.kind == TypeKind::Function
                && definition.parameters == inputs
                && definition.result == output
        };
        let result = types.get(function.result_type);
        match (self, function.parameters.as_slice()) {
            (Self::All, [jobs]) => {
                if let (Some(work), Some(output)) =
                    (list_item(jobs.ty), list_item(function.result_type))
                {
                    callback(work, &[], output)
                } else {
                    false
                }
            }
            (Self::Race, [jobs]) if result.kind == TypeKind::Choice => {
                let [none, some] = result.cases.as_slice() else {
                    return false;
                };
                let [output] = some.fields.as_slice() else {
                    return false;
                };
                none.name == "None"
                    && none.fields.is_empty()
                    && some.name == "Some"
                    && list_item(jobs.ty).is_some_and(|work| callback(work, &[], output.ty))
            }
            (Self::Both, [left, right]) if result.kind == TypeKind::Tuple => {
                if let [a, b] = result.parameters.as_slice() {
                    callback(left.ty, &[], *a) && callback(right.ty, &[], *b)
                } else {
                    false
                }
            }
            (Self::Map, [items, bound, work]) if types.get(bound.ty).kind == TypeKind::Int => {
                if let (Some(input), Some(output)) =
                    (list_item(items.ty), list_item(function.result_type))
                {
                    callback(work.ty, &[input], output)
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn jobs(self, args: &[Value]) -> Option<(Vec<Job>, usize)> {
        let max = MO_LIMIT_TASK_WORKERS as usize;
        let zero_arg = |closure: &Value| Job {
            closure: closure.clone(),
            args: Vec::new(),
        };
        match (self, args) {
            (Self::All | Self::Race, [tasks]) => {
                Some((tasks.as_list().iter().map(zero_arg).collect(), max))
            }
            (Self::Both, [left, right]) => Some((vec![zero_arg(left), zero_arg(right)], 2)),
            (Self::Map, [items, bound, work]) => {
                let bound = usize::try_from(bound.as_int())
                    .ok()
                    .filter(|bound| (1..=max).contains(bound))?;
                let jobs = items
                    .as_list()
                    .iter()
                    .map(|value| Job {
                        closure: work.clone(),
                        args: vec![value.clone()],
                    })
                    .collect();
                Some((jobs, bound))
            }
            _ => None,
        }
    }

    fn result(self, ctx: &ExecCtx<'_, '_, '_>, ty: u32, values: Vec<Value>) -> TaskResult {
        let result = match self {
            Self::All | Self::Map => ctx.heap.alloc_list(VecDeque::from(values)),
            Self::Race => ctx
                .heap
                .make_option(&ctx.file.types, ty, values.into_iter().next()),
            Self::Both => {
                let Some(layout) = ctx.file.types.find_tuple_layout(ty) else {
                    return Err(Box::new(ControlledOutcome::Stopped(oom_defect(
                        ctx.limits.heap_size,
                    ))));
                };
                ctx.heap.construct(&ctx.file.types, layout, values)
            }
        };
        result.map_err(|_| Box::new(ControlledOutcome::Stopped(oom_defect(ctx.limits.heap_size))))
    }
}

enum WorkerResult {
    Returned(SavedValue),
    Failed(Defect),
    Stopped(Defect),
    Cancelled,
}

struct Branch {
    outcome: WorkerResult,
    recorder: Option<TraceRecorder>,
}

struct WorkerRun<'a> {
    file: &'a BytecodeFile,
    decoded: &'a [crate::decode::DecodedFunction],
    image: &'a WorkerImageSeed,
    job: &'a WorkerJob,
    budget: HeapBudget,
    limits: Limits,
    cancel: Arc<AtomicBool>,
    recorder: Option<TraceRecorder>,
    work: Option<&'a AtomicU64>,
    steps: &'a AtomicU64,
}

fn run_worker(worker: WorkerRun<'_>) -> WorkerResult {
    let WorkerRun {
        file,
        decoded,
        image,
        job,
        budget,
        limits,
        cancel,
        recorder,
        work,
        steps,
    } = worker;
    let memory = || WorkerResult::Stopped(oom_defect(limits.heap_size));
    let heap = Heap::with_budget_and_hash_key(budget, image.hash_key);
    let mut host = match image.host.start(Arc::clone(&cancel)) {
        Ok(host) => host,
        Err(error) => return WorkerResult::Stopped(host_error_to_defect(error, limits.heap_size)),
    };
    if let Some(recorder) = recorder {
        host.set_trace_recorder(recorder);
    }
    let Some(constants) = image
        .constants
        .iter()
        .map(|seed| seed.restore(&heap, &file.types, &mut host))
        .collect::<Option<Vec<_>>>()
    else {
        return memory();
    };
    let mut globals = Vec::with_capacity(image.globals.len());
    for seed in &image.globals {
        globals.push(match seed {
            Some(seed) => {
                let Some(value) = seed.restore(&heap, &file.types, &mut host) else {
                    return memory();
                };
                Some(value)
            }
            None => None,
        });
    }
    let mut captureless = HashMap::new();
    for (index, layout) in file.types.layouts.iter().enumerate() {
        if layout.kind == LayoutKind::Closure && layout.fields.is_empty() {
            let Ok(value) = heap.alloc_closure(index as u32, layout.function, Vec::new()) else {
                return memory();
            };
            captureless.insert(layout.function, value);
        }
    }
    let Some(closure) = job.closure.restore(&heap, &file.types, &mut host) else {
        return memory();
    };
    let HeapObj::Closure { function, .. } = closure.as_heap_ref().obj() else {
        return memory();
    };
    let function = *function;
    let Some(args) = job
        .args
        .iter()
        .map(|seed| seed.restore(&heap, &file.types, &mut host))
        .collect::<Option<Vec<_>>>()
    else {
        return memory();
    };
    let definition = &file.functions[function as usize];
    let mut stack_bytes = frame_size_bytes(definition.register_types.len());
    if limits.call_depth == 0 || stack_bytes > limits.stack_size {
        let (name, limit) = if limits.call_depth == 0 {
            ("--max-depth", limits.call_depth as usize)
        } else {
            ("--max-stack", limits.stack_size)
        };
        return WorkerResult::Stopped(Defect {
            reason: "out of stack".to_owned(),
            limit_name: Some(name),
            limit,
            detail: None,
            frames: Vec::new(),
            variables: Vec::new(),
            variables_unavailable: false,
        });
    }
    let mut stack = VmStack::with_initial_frame(file, function, args, stack_bytes);
    let environment = definition.parameters.len();
    stack.regs[environment] = closure;
    stack.states[environment] = RegState::Owned;
    let mut running = || {
        !cancel.load(Ordering::Relaxed)
            && work.is_none_or(|work| {
                work.try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
            })
    };
    let mut ctx = ExecCtx {
        file,
        decoded,
        constants: &constants,
        captureless: &captureless,
        globals: Globals::ReadOnly(&globals),
        heap: &heap,
        host: &mut host,
        limits,
        stack: &mut stack,
        stack_bytes: &mut stack_bytes,
        work_remaining: None,
        keep_running: Some(&mut running),
        trace: None,
        observer: None,
        pause_at_step: None,
        steps_done: 0,
        captured: None,
        inspect_target: None,
        inspected: None,
    };
    let outcome = ctx.run_controlled();
    steps.store(ctx.steps_done, Ordering::Relaxed);
    match outcome {
        ControlledOutcome::Returned(value) => {
            SavedValue::new(&heap, &file.types, definition.result_type, &value)
                .map_or_else(memory, WorkerResult::Returned)
        }
        ControlledOutcome::Stopped(defect) => WorkerResult::Stopped(defect),
        ControlledOutcome::Failed(defect) => WorkerResult::Failed(defect),
        ControlledOutcome::Cancelled => WorkerResult::Cancelled,
    }
}

fn run_inline(ctx: &mut ExecCtx<'_, '_, '_>, job: Job) -> ControlledOutcome {
    let HeapObj::Closure { function, .. } = job.closure.as_heap_ref().obj() else {
        return ControlledOutcome::Stopped(oom_defect(ctx.limits.heap_size));
    };
    let function = *function;
    let definition = &ctx.file.functions[function as usize];
    let mut frame_bytes = frame_size_bytes(definition.register_types.len());
    let limits = Limits {
        stack_size: ctx.limits.stack_size.saturating_sub(*ctx.stack_bytes),
        call_depth: ctx
            .limits
            .call_depth
            .saturating_sub(ctx.stack.frames.len() as u32),
        ..ctx.limits
    };
    if limits.call_depth == 0 {
        return ctx.stop(
            "out of stack",
            Some("--max-depth"),
            ctx.limits.call_depth as usize,
            None,
        );
    }
    if frame_bytes > limits.stack_size {
        return ctx.stop(
            "out of stack",
            Some("--max-stack"),
            ctx.limits.stack_size,
            None,
        );
    }
    let mut stack = VmStack::with_initial_frame(ctx.file, function, job.args, frame_bytes);
    let environment = definition.parameters.len();
    stack.regs[environment] = job.closure;
    stack.states[environment] = RegState::Owned;
    let restore_inline = ctx.host.set_inline_tasks(true);
    let mut inline = ExecCtx {
        file: ctx.file,
        decoded: ctx.decoded,
        constants: ctx.constants,
        captureless: ctx.captureless,
        globals: Globals::ReadOnly(ctx.globals.as_slice()),
        heap: ctx.heap,
        host: ctx.host,
        limits,
        stack: &mut stack,
        stack_bytes: &mut frame_bytes,
        work_remaining: ctx.work_remaining,
        keep_running: ctx.keep_running.as_deref_mut(),
        trace: ctx.trace,
        observer: None,
        pause_at_step: ctx
            .pause_at_step
            .map(|target| target.saturating_sub(ctx.steps_done)),
        steps_done: 0,
        captured: None,
        inspect_target: ctx.inspect_target.clone(),
        inspected: None,
    };
    let outcome = inline.run_controlled();
    inline.host.set_inline_tasks(restore_inline);
    let used = inline.steps_done;
    let budget = inline.work_remaining;
    let inspected = inline.inspected;
    if let Some(mut snapshot) = inline.captured {
        let parent = ctx.capture_snapshot(ctx.steps_done, false, None);
        snapshot.frames.extend(parent.frames);
        snapshot.step = snapshot.step.saturating_add(ctx.steps_done);
        ctx.captured = Some(snapshot);
        ctx.inspected = inspected;
    }
    ctx.steps_done = ctx.steps_done.saturating_add(used);
    ctx.work_remaining = budget;
    outcome
}

fn call_site(ctx: &ExecCtx<'_, '_, '_>) -> u64 {
    let frame = ctx.cur_frame();
    (u64::from(frame.function) << 32) | u64::from(frame.pc)
}

fn execute_inline(
    task: Task,
    ctx: &mut ExecCtx<'_, '_, '_>,
    result_ty: u32,
    jobs: Vec<Job>,
) -> TaskResult {
    let site = call_site(ctx);
    let count = jobs.len();
    let order = if let Some(chaos) = ctx.host.chaos() {
        chaos.task_order(count)
    } else if task == Task::Race && count != 0 {
        let chosen = ctx
            .host
            .trace_player()
            .and_then(|player| player.task_choice(site))
            .unwrap_or_default() as usize;
        if chosen >= count {
            return Err(Box::new(ctx.stop(
                "trace recorded an invalid task branch",
                None,
                0,
                None,
            )));
        }
        vec![chosen]
    } else {
        (0..count).collect()
    };
    let mut jobs = jobs.into_iter().map(Some).collect::<Vec<_>>();
    let mut results = vec![None; count];
    for mut index in order {
        if task != Task::Race
            && let Some(chosen) = ctx
                .host
                .trace_player()
                .and_then(|player| player.task_choice(site))
        {
            index = chosen as usize;
        }
        if index >= jobs.len() {
            return Err(Box::new(ctx.stop(
                "trace recorded an invalid task branch",
                None,
                0,
                None,
            )));
        }
        let Some(job) = jobs[index].take() else {
            return Err(Box::new(ctx.stop(
                "task branch was scheduled twice",
                None,
                0,
                None,
            )));
        };
        if task == Task::Race
            && let Some(recorder) = ctx.host.trace_recorder()
        {
            recorder.record_task_choice(site, index as u32);
        }
        match run_inline(ctx, job) {
            ControlledOutcome::Returned(value) if task == Task::Race => {
                return task.result(ctx, result_ty, vec![value]);
            }
            ControlledOutcome::Returned(value) => results[index] = Some(value),
            outcome => return Err(Box::new(outcome)),
        }
    }
    task.result(ctx, result_ty, results.into_iter().flatten().collect())
}

fn transferable(types: &TypeTable, root: u32) -> bool {
    let mut todo = vec![root];
    let mut seen = std::collections::HashSet::new();
    while let Some(ty) = todo.pop() {
        if !seen.insert(ty) {
            continue;
        }
        let definition = types.get(ty);
        if matches!(
            definition.kind,
            TypeKind::Function | TypeKind::Capability | TypeKind::Env
        ) {
            return false;
        }
        todo.extend(definition.parameters.iter().copied());
        todo.extend(definition.fields.iter().map(|field| field.ty));
        todo.extend(
            definition
                .cases
                .iter()
                .flat_map(|case| case.fields.iter().map(|field| field.ty)),
        );
    }
    true
}

pub(crate) fn execute(
    task: Task,
    ctx: &mut ExecCtx<'_, '_, '_>,
    result_ty: u32,
) -> Option<TaskResult> {
    if ctx.host.tasks_are_inline() || ctx.observer.is_some() {
        return None;
    }
    let (jobs, bound) = task.jobs(&ctx.stack.scratch_args)?;
    if ctx.host.parallel_tasks_enabled()
        && ctx.host.chaos().is_none()
        && ctx.trace.is_none()
        && ctx.pause_at_step.is_none()
        && jobs.len() > 1
        && bound > 1
        && transferable(&ctx.file.types, result_ty)
        && let Some(result) = execute_parallel(task, ctx, result_ty, &jobs, bound)
    {
        return Some(result);
    }
    Some(execute_inline(task, ctx, result_ty, jobs))
}

fn execute_parallel(
    task: Task,
    ctx: &mut ExecCtx<'_, '_, '_>,
    result_ty: u32,
    jobs: &[Job],
    bound: usize,
) -> Option<TaskResult> {
    let site = call_site(ctx);
    let permits = Permits::reserve(bound.min(jobs.len()));
    if permits.0 < 2 {
        return None;
    }
    let jobs = jobs
        .iter()
        .map(|job| WorkerJob::snapshot(job, ctx))
        .collect::<Option<Vec<_>>>()?;
    let image = Image::fork_worker_seed(ctx)?;
    let recorder = ctx.host.trace_recorder();
    let limits = Limits {
        stack_size: ctx.limits.stack_size.saturating_sub(*ctx.stack_bytes),
        call_depth: ctx
            .limits
            .call_depth
            .saturating_sub(ctx.stack.frames.len() as u32),
        ..ctx.limits
    };
    let file = ctx.file;
    let decoded = ctx.decoded;
    let budget = ctx.heap.budget();
    let work = ctx.work_remaining.map(AtomicU64::new);
    let mut values = Vec::with_capacity(jobs.len());
    for (batch, jobs) in jobs.chunks(permits.0).enumerate() {
        let started = (0..jobs.len())
            .map(|_| Arc::new(AtomicBool::new(false)))
            .collect::<Vec<_>>();
        let selected = AtomicUsize::new(usize::MAX);
        let steps = (0..jobs.len())
            .map(|_| AtomicU64::new(0))
            .collect::<Vec<_>>();
        let branches = thread::scope(|scope| {
            let workers = jobs
                .iter()
                .enumerate()
                .map(|(index, job)| {
                    let cancel = Arc::clone(&started[index]);
                    let all = &started;
                    let image = &image;
                    let selected = &selected;
                    let recorder = recorder.as_ref().map(TraceRecorder::fork_task_branch);
                    let work = work.as_ref();
                    let steps = &steps[index];
                    thread::Builder::new()
                        .name("mo-task".to_owned())
                        .spawn_scoped(scope, move || {
                            let outcome = run_worker(WorkerRun {
                                file,
                                decoded,
                                image,
                                job,
                                budget: budget.clone(),
                                limits,
                                cancel,
                                recorder: recorder.clone(),
                                work,
                                steps,
                            });
                            match &outcome {
                                WorkerResult::Returned(_) if task == Task::Race => {
                                    if selected
                                        .compare_exchange(
                                            usize::MAX,
                                            index,
                                            Ordering::AcqRel,
                                            Ordering::Acquire,
                                        )
                                        .is_ok()
                                    {
                                        for (sibling, flag) in all.iter().enumerate() {
                                            if sibling != index {
                                                flag.store(true, Ordering::Release);
                                            }
                                        }
                                    }
                                }
                                WorkerResult::Failed(_) | WorkerResult::Stopped(_) => {
                                    if task == Task::Race {
                                        let failure = usize::MAX - 1 - index;
                                        let _ = selected.compare_exchange(
                                            usize::MAX,
                                            failure,
                                            Ordering::AcqRel,
                                            Ordering::Acquire,
                                        );
                                    }
                                    for (sibling, flag) in all.iter().enumerate() {
                                        if sibling != index {
                                            flag.store(true, Ordering::Release);
                                        }
                                    }
                                }
                                _ => {}
                            }
                            Branch { outcome, recorder }
                        })
                })
                .collect::<Vec<_>>();
            if let Some(keep) = &mut ctx.keep_running {
                while workers
                    .iter()
                    .filter_map(|thread| thread.as_ref().ok())
                    .any(|thread| !thread.is_finished())
                {
                    if !keep() {
                        for flag in &started {
                            flag.store(true, Ordering::Release);
                        }
                        break;
                    }
                    thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            workers
                .into_iter()
                .map(|worker| worker.ok().and_then(|worker| worker.join().ok()))
                .collect::<Vec<_>>()
        });
        ctx.work_remaining = work
            .as_ref()
            .map(|remaining| remaining.load(Ordering::Relaxed));
        let winner = selected.load(Ordering::Acquire);
        if task == Task::Race
            && let Some(Some(branch)) = branches.get(winner)
            && let WorkerResult::Returned(value) = &branch.outcome
        {
            ctx.steps_done = ctx
                .steps_done
                .saturating_add(steps[winner].load(Ordering::Relaxed));
            if let Some(recorder) = &recorder {
                recorder.record_task_choice(site, (batch * permits.0 + winner) as u32);
                if let Some(child) = &branch.recorder {
                    recorder.append_task_branch(child);
                }
            }
            let Some(value) = value.restore(ctx.heap, &ctx.file.types) else {
                return Some(Err(Box::new(ControlledOutcome::Stopped(oom_defect(
                    ctx.limits.heap_size,
                )))));
            };
            return Some(task.result(ctx, result_ty, vec![value]));
        }
        if let Some((index, branch)) = branches.iter().enumerate().find_map(|(index, branch)| {
            let branch = branch.as_ref()?;
            matches!(
                branch.outcome,
                WorkerResult::Stopped(_) | WorkerResult::Failed(_)
            )
            .then_some((index, branch))
        }) {
            ctx.steps_done = ctx
                .steps_done
                .saturating_add(steps[index].load(Ordering::Relaxed));
            if let Some(recorder) = &recorder {
                recorder.record_task_choice(site, (batch * permits.0 + index) as u32);
                if let Some(child) = &branch.recorder {
                    recorder.append_task_branch(child);
                }
            }
            let with_parent = |defect: &Defect| {
                let mut defect = defect.clone();
                defect.frames.extend(
                    ctx.capture_snapshot(ctx.steps_done, false, None)
                        .frames
                        .into_iter()
                        .map(|frame| {
                            let span = ctx.file.find_span(frame.function, frame.pc);
                            crate::DefectFrame {
                                function: frame.function,
                                pc: frame.pc,
                                span,
                            }
                        }),
                );
                defect
            };
            let failure = match &branch.outcome {
                WorkerResult::Failed(defect) => ControlledOutcome::Failed(with_parent(defect)),
                WorkerResult::Stopped(defect) => ControlledOutcome::Stopped(with_parent(defect)),
                _ => ControlledOutcome::Cancelled,
            };
            return Some(Err(Box::new(failure)));
        }
        let mut cancelled = false;
        for (branch, steps) in branches.into_iter().zip(steps) {
            let Some(Branch {
                outcome,
                recorder: child,
            }) = branch
            else {
                let defect = host_error_to_defect(
                    mo_host::HostError::Internal {
                        reason: "could not start or join a task worker",
                    },
                    ctx.limits.heap_size,
                );
                return Some(Err(Box::new(ControlledOutcome::Stopped(defect))));
            };
            if matches!(outcome, WorkerResult::Cancelled) {
                cancelled = true;
                continue;
            }
            ctx.steps_done = ctx.steps_done.saturating_add(steps.load(Ordering::Relaxed));
            if let (Some(recorder), Some(child)) = (&recorder, &child) {
                recorder.append_task_branch(child);
            }
            match outcome {
                WorkerResult::Returned(value) => {
                    let Some(value) = value.restore(ctx.heap, &ctx.file.types) else {
                        return Some(Err(Box::new(ControlledOutcome::Stopped(oom_defect(
                            ctx.limits.heap_size,
                        )))));
                    };
                    values.push(value);
                }
                WorkerResult::Stopped(defect) => {
                    return Some(Err(Box::new(ControlledOutcome::Stopped(defect))));
                }
                WorkerResult::Failed(defect) => {
                    return Some(Err(Box::new(ControlledOutcome::Failed(defect))));
                }
                WorkerResult::Cancelled => {}
            }
        }
        if cancelled {
            return Some(Err(Box::new(ControlledOutcome::Cancelled)));
        }
    }
    Some(task.result(ctx, result_ty, values))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_permits_share_one_process_limit() {
        let nearly_all = Permits::reserve(MO_LIMIT_TASK_WORKERS as usize - 1);
        assert_eq!(nearly_all.0, MO_LIMIT_TASK_WORKERS as usize - 1);
        let last = Permits::reserve(8);
        assert_eq!(last.0, 1);
        assert_eq!(Permits::reserve(1).0, 0);
        drop(last);
        assert_eq!(Permits::reserve(8).0, 1);
        drop(nearly_all);
        assert_eq!(
            Permits::reserve(MO_LIMIT_TASK_WORKERS as usize).0,
            MO_LIMIT_TASK_WORKERS as usize
        );
    }
}
