use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use mo_bytecode::load as load_bytecode;
use mo_check::CheckedProgram;
use mo_def::limits::{MO_CLI_ANCHOR_INSTRUCTIONS, MO_SOURCE_STACK_SIZE};
use mo_host::chaos::ChaosController;
use mo_vm::{CoverageCollector, Image};

use crate::builders::Builders;
use crate::deadline::Deadline;
use crate::fakes::Fakes;
use crate::inputs::{InputFactory, InputLimits, Inputs};
use crate::promises::{Trial, evaluate_promise_trial, make_promise_process};
use crate::render::{ChaosReceiptStats, ReceiptMetrics, SimReceiptStats, TestOutcome};
use crate::runner::{
    TestConfig, build_sim_config, chaos_rate_for_seed, record_chaos_report, record_sim_report,
};

pub(crate) struct PromisePoolSpec<'a> {
    pub config: &'a TestConfig,
    pub program: &'a CheckedProgram,
    pub wire: &'a [u8],
    pub anchors: bool,
    pub coverage: Option<&'a CoverageCollector>,
    pub function: u32,
    pub parameters: &'a [u32],
    pub obs_name: &'a [u8],
    pub limits: InputLimits,
}

#[derive(Clone, Copy)]
pub(crate) struct ScanJob {
    pub input_ordinal: u64,
    pub relate: bool,
    pub fault_runs: usize,
    pub base_fault_seed: u64,
    pub remaining_us: Option<u64>,
}

struct WorkerScanResult {
    sim: SimReceiptStats,
    chaos: ChaosReceiptStats,
    seen_mask: u64,
    timed_out: bool,
}

struct PoolControl {
    generation: u64,
    shutdown: bool,
    live_workers: usize,
    active_workers: usize,
    job: Option<ScanJob>,
    results: Vec<WorkerScanResult>,
}

struct PoolState {
    control: Mutex<PoolControl>,
    work_cv: Condvar,
    done_cv: Condvar,
    next_s: AtomicUsize,
    lowest_fail: AtomicUsize,
}

pub(crate) struct PromiseScanOutcome {
    pub lowest_fail: Option<usize>,
    pub seen_mask: u64,
    pub timed_out: bool,
}

pub(crate) struct PromiseSeedPool {
    state: Arc<PoolState>,
}

impl Drop for PromiseSeedPool {
    fn drop(&mut self) {
        let mut ctrl = self
            .state
            .control
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        ctrl.shutdown = true;
        self.state.work_cv.notify_all();
    }
}

impl PromiseSeedPool {
    pub(crate) fn spawn<'scope, 'env>(
        scope: &'scope std::thread::Scope<'scope, 'env>,
        spec: PromisePoolSpec<'env>,
        extra_workers: usize,
    ) -> Self {
        let state = Arc::new(PoolState {
            control: Mutex::new(PoolControl {
                generation: 0,
                shutdown: false,
                live_workers: extra_workers,
                active_workers: 0,
                job: None,
                results: Vec::new(),
            }),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
            next_s: AtomicUsize::new(1),
            lowest_fail: AtomicUsize::new(usize::MAX),
        });
        let spec_ref = Arc::new(spec);
        for _ in 0..extra_workers {
            let st = Arc::clone(&state);
            let sp = Arc::clone(&spec_ref);
            let spawned = std::thread::Builder::new()
                .name("mo-promise-sim".to_string())
                .stack_size(MO_SOURCE_STACK_SIZE as usize)
                .spawn_scoped(scope, move || {
                    run_worker_loop(&st, &sp);
                });
            if spawned.is_err() {
                let mut ctrl = state.control.lock().unwrap_or_else(PoisonError::into_inner);
                ctrl.live_workers = ctrl.live_workers.saturating_sub(1);
            }
        }
        Self { state }
    }

    pub(crate) fn scan<F>(
        &self,
        job: ScanJob,
        receipt: &mut ReceiptMetrics,
        mut run_main_seed: F,
    ) -> PromiseScanOutcome
    where
        F: FnMut(usize, &mut SimReceiptStats, &mut ChaosReceiptStats) -> Option<(TestOutcome, u64)>,
    {
        self.state.next_s.store(1, Ordering::Release);
        self.state.lowest_fail.store(usize::MAX, Ordering::Release);
        {
            let mut ctrl = self
                .state
                .control
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            ctrl.results.clear();
            ctrl.job = Some(job);
            ctrl.active_workers = ctrl.live_workers;
            ctrl.generation += 1;
            self.state.work_cv.notify_all();
        }

        let mut main_sim = SimReceiptStats::default();
        let mut main_chaos = ChaosReceiptStats::default();
        let mut main_seen_mask = 0u64;
        let mut main_timed_out = false;
        loop {
            let s = self.state.next_s.fetch_add(1, Ordering::Relaxed);
            if s >= job.fault_runs || s >= self.state.lowest_fail.load(Ordering::Acquire) {
                break;
            }
            match run_main_seed(s, &mut main_sim, &mut main_chaos) {
                Some((TestOutcome::Passed, mask)) => {
                    main_seen_mask |= mask;
                }
                Some((_, _)) => {
                    self.state.lowest_fail.fetch_min(s, Ordering::AcqRel);
                    break;
                }
                None => {
                    main_timed_out = true;
                    break;
                }
            }
        }

        let worker_results = {
            let mut ctrl = self
                .state
                .control
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            while ctrl.active_workers > 0 {
                ctrl = self
                    .state
                    .done_cv
                    .wait(ctrl)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            ctrl.job = None;
            std::mem::take(&mut ctrl.results)
        };

        let mut seen_mask = main_seen_mask;
        let mut timed_out = main_timed_out;
        let main_tmp = ReceiptMetrics {
            sim: main_sim,
            chaos: main_chaos,
            ..Default::default()
        };
        receipt.merge(&main_tmp);
        for res in worker_results {
            seen_mask |= res.seen_mask;
            timed_out |= res.timed_out;
            let tmp = ReceiptMetrics {
                sim: res.sim,
                chaos: res.chaos,
                ..Default::default()
            };
            receipt.merge(&tmp);
        }

        let min_fail = self.state.lowest_fail.load(Ordering::Acquire);
        PromiseScanOutcome {
            lowest_fail: (min_fail < usize::MAX).then_some(min_fail),
            seen_mask,
            timed_out,
        }
    }
}

fn worker_mark_dead(state: &PoolState) {
    let mut ctrl = state.control.lock().unwrap_or_else(PoisonError::into_inner);
    ctrl.live_workers = ctrl.live_workers.saturating_sub(1);
    if ctrl.active_workers > ctrl.live_workers {
        ctrl.active_workers = ctrl.live_workers;
        if ctrl.active_workers == 0 {
            state.done_cv.notify_one();
        }
    }
}

fn run_worker_loop(state: &PoolState, spec: &PromisePoolSpec<'_>) {
    let Ok(bc_file) = load_bytecode(spec.wire) else {
        worker_mark_dead(state);
        return;
    };
    let init = if spec.anchors {
        Image::init_bounded(bc_file, spec.config.limits, MO_CLI_ANCHOR_INSTRUCTIONS)
    } else {
        Image::init(bc_file, spec.config.limits)
    };
    let Ok(mut image) = init else {
        worker_mark_dead(state);
        return;
    };
    if let Some(cov) = spec.coverage {
        image.enable_coverage(cov.clone());
    }
    let file = image.file();
    let w_deadline = Rc::new(RefCell::new(Deadline::none()));
    let w_fakes = Fakes::new(&file.types);
    let Ok(w_builders) = Builders::new(
        spec.program,
        &image,
        spec.config.limits,
        Rc::clone(&w_deadline),
    ) else {
        worker_mark_dead(state);
        return;
    };
    let mut w_factories: Vec<Box<dyn InputFactory + '_>> = Vec::new();
    for f in w_fakes.factories(&file.types) {
        w_factories.push(Box::new(f));
    }
    for b in w_builders.factories() {
        w_factories.push(Box::new(b));
    }
    let mut w_inputs = {
        let fac_refs: Vec<&dyn InputFactory> = w_factories.iter().map(|b| b.as_ref()).collect();
        let Ok(inp) = Inputs::init(
            &file.types,
            spec.parameters,
            spec.obs_name,
            spec.limits,
            &fac_refs,
        ) else {
            worker_mark_dead(state);
            return;
        };
        inp
    };

    let mut seen_gen = 0u64;
    loop {
        let job = {
            let mut ctrl = state.control.lock().unwrap_or_else(PoisonError::into_inner);
            while !ctrl.shutdown && ctrl.generation == seen_gen {
                ctrl = state
                    .work_cv
                    .wait(ctrl)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if ctrl.shutdown {
                return;
            }
            seen_gen = ctrl.generation;
            ctrl.job
        };
        let Some(job) = job else {
            continue;
        };

        *w_deadline.borrow_mut() = match job.remaining_us {
            Some(us) => Deadline::start_microseconds(us).unwrap_or_else(|_| Deadline::none()),
            None => Deadline::none(),
        };

        let mut local_sim = SimReceiptStats::default();
        let mut local_chaos = ChaosReceiptStats::default();
        let mut local_seen_mask = 0u64;
        let mut local_timed_out = false;

        loop {
            let s = state.next_s.fetch_add(1, Ordering::Relaxed);
            if s >= job.fault_runs || s >= state.lowest_fail.load(Ordering::Acquire) {
                break;
            }
            if !w_deadline.borrow_mut().running() {
                local_timed_out = true;
                break;
            }
            let s_seed = job.base_fault_seed.wrapping_add(s as u64);
            let s_rate = chaos_rate_for_seed(spec.config, s_seed);
            let s_sim_cfg = spec
                .config
                .sim
                .then(|| build_sim_config(spec.config, s_seed, None));
            let s_chaos_opt = spec.config.chaos.then_some((s_seed, s_rate, None));
            let s_proc = make_promise_process(&image, spec.config, s_sim_cfg, s_chaos_opt);
            w_fakes.reset_pending();
            w_builders.begin(job.input_ordinal);
            w_inputs.seek(job.input_ordinal);
            let mut fac_muts: Vec<&mut (dyn InputFactory + '_)> =
                w_factories.iter_mut().map(Box::as_mut).collect();
            let Ok((mut vals, _)) = w_inputs.next(s_proc.heap(), &mut fac_muts) else {
                break;
            };
            let trace = w_builders.relate(&mut vals, spec.parameters, job.relate);
            let mut next_cand = Trial {
                process: Some(s_proc),
                trace,
                input: vals,
                has_input: true,
                ..Trial::default()
            };
            if !evaluate_promise_trial(&mut next_cand, file, spec.function, &w_deadline, None) {
                local_timed_out = true;
                break;
            }
            if spec.config.sim && next_cand.sim_report.as_ref().is_some_and(|r| r.exercised) {
                record_sim_report(&mut local_sim, spec.config, next_cand.sim_report.as_ref());
            }
            if spec.config.chaos
                && next_cand
                    .chaos_controller
                    .as_ref()
                    .is_some_and(ChaosController::exercised)
            {
                record_chaos_report(
                    &mut local_chaos,
                    spec.config,
                    next_cand.chaos_controller.as_ref(),
                );
            }
            if next_cand.outcome != TestOutcome::Passed {
                state.lowest_fail.fetch_min(s, Ordering::AcqRel);
                break;
            }
            local_seen_mask |= next_cand.seen_mask;
        }

        let mut ctrl = state.control.lock().unwrap_or_else(PoisonError::into_inner);
        ctrl.results.push(WorkerScanResult {
            sim: local_sim,
            chaos: local_chaos,
            seen_mask: local_seen_mask,
            timed_out: local_timed_out,
        });
        ctrl.active_workers = ctrl.active_workers.saturating_sub(1);
        if ctrl.active_workers == 0 {
            state.done_cv.notify_one();
        }
    }
}
