use std::collections::{BTreeSet, HashSet};
use std::fmt::Write as _;

use mo_def::limits::{MO_LIMIT_PROCESS_SIM_STEPS, MO_LIMIT_PROCESS_SIM_TRACE_EVENTS};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimConfig {
    pub seed: u64,
    pub enable_jitter: bool,
    pub enable_reorder: bool,
    pub enable_timer_storms: bool,
    pub duplicate_rate_pct: u8,
    pub crash_rate_pct: u8,
    pub crash_unsupervised: bool,
    pub code_swap_rate_pct: u8,
    pub active_faults: Option<BTreeSet<usize>>,
    pub record_trace: bool,
    pub verify_invariants: bool,
}

impl SimConfig {
    #[must_use]
    pub fn basic(seed: u64) -> Self {
        Self {
            seed,
            enable_jitter: false,
            enable_reorder: false,
            enable_timer_storms: false,
            duplicate_rate_pct: 0,
            crash_rate_pct: 0,
            crash_unsupervised: false,
            code_swap_rate_pct: 0,
            active_faults: None,
            record_trace: false,
            verify_invariants: false,
        }
    }

    #[must_use]
    pub fn vopr(seed: u64) -> Self {
        Self {
            seed,
            enable_jitter: true,
            enable_reorder: true,
            enable_timer_storms: true,
            duplicate_rate_pct: 0,
            crash_rate_pct: 0,
            crash_unsupervised: false,
            code_swap_rate_pct: 0,
            active_faults: None,
            record_trace: true,
            verify_invariants: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimFaultEvent {
    pub index: usize,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimTraceEvent {
    pub tick_us: u64,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimReport {
    pub seed: u64,
    pub trace: Vec<SimTraceEvent>,
    pub faults: Vec<SimFaultEvent>,
    pub exercised: bool,
}

impl SimReport {
    #[must_use]
    pub fn render_trace(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(&mut out, "seed={}", self.seed);
        for ev in &self.trace {
            let _ = writeln!(&mut out, "t={}us {}", ev.tick_us, ev.detail);
        }
        out
    }

    #[must_use]
    pub fn short_trace(&self, max_events: usize) -> String {
        let take = self.trace.len().min(max_events);
        let start = self.trace.len().saturating_sub(take);
        self.trace[start..]
            .iter()
            .map(|ev| format!("t={}us:{}", ev.tick_us, ev.detail))
            .collect::<Vec<_>>()
            .join(" -> ")
    }
}

pub(crate) struct SimDriver {
    pub(crate) config: SimConfig,
    rng_state: u64,
    rng_draws: u64,
    pub(crate) virtual_now_us: u64,
    pub(crate) sim_steps: u64,
    next_fault_index: usize,
    trace: Vec<SimTraceEvent>,
    faults: Vec<SimFaultEvent>,
    pub(crate) code_swap_sent: HashSet<u64>,
}

impl SimDriver {
    pub(crate) fn new(seed: u64) -> Self {
        Self::with_config(SimConfig::basic(seed))
    }

    pub(crate) fn with_config(config: SimConfig) -> Self {
        Self {
            rng_state: config.seed,
            rng_draws: 0,
            config,
            virtual_now_us: 0,
            sim_steps: 0,
            next_fault_index: 0,
            trace: Vec::new(),
            faults: Vec::new(),
            code_swap_sent: HashSet::new(),
        }
    }

    pub(crate) fn step_budget(&mut self) -> bool {
        if self.sim_steps >= MO_LIMIT_PROCESS_SIM_STEPS {
            return false;
        }
        self.sim_steps += 1;
        true
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.rng_draws += 1;
        self.rng_state = self.rng_state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.rng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(crate) fn pick_index(&mut self, len: usize) -> usize {
        if len <= 1 {
            return 0;
        }
        (self.next_u64() % (len as u64)) as usize
    }

    pub(crate) fn try_inject_fault(&mut self, kind: impl FnOnce() -> String) -> Option<usize> {
        let index = self.next_fault_index;
        self.next_fault_index += 1;
        let enabled = self
            .config
            .active_faults
            .as_ref()
            .is_none_or(|set| set.contains(&index));
        if enabled {
            if self.config.record_trace {
                self.faults.push(SimFaultEvent {
                    index,
                    kind: kind(),
                });
            }
            Some(index)
        } else {
            None
        }
    }

    pub(crate) fn log(&mut self, detail: String) {
        if self.config.record_trace && self.trace.len() < MO_LIMIT_PROCESS_SIM_TRACE_EVENTS as usize
        {
            self.trace.push(SimTraceEvent {
                tick_us: self.virtual_now_us,
                detail,
            });
        }
    }

    pub(crate) fn into_report(self) -> SimReport {
        SimReport {
            seed: self.config.seed,
            trace: self.trace,
            faults: self.faults,
            exercised: self.rng_draws > 0 || self.next_fault_index > 0,
        }
    }
}
