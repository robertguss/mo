use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

pub(crate) struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub(crate) fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(crate) fn roll_percent(&mut self, rate: u8) -> bool {
        (self.next_u64() % 100) < u64::from(rate)
    }

    pub(crate) fn range_u64(&mut self, max: u64) -> u64 {
        if max == 0 {
            return 0;
        }
        self.next_u64() % max
    }
}

#[derive(Debug, Clone)]
pub struct ChaosFaultEvent {
    pub index: usize,
    pub kind: String,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct ChaosConfig {
    pub seed: u64,
    pub fault_rate_percent: u8,
    pub max_clock_jitter_us: i64,
    pub allowed_faults: Option<BTreeSet<usize>>,
}

struct ChaosInner {
    rng: SplitMix64,
    rate: u8,
    max_clock_jitter_us: i64,
    allowed: Option<BTreeSet<usize>>,
    next_index: usize,
    rng_used: bool,
    events: Vec<ChaosFaultEvent>,
}

#[derive(Clone)]
pub struct ChaosController {
    inner: Arc<Mutex<ChaosInner>>,
}

impl ChaosController {
    pub fn task_order(&self, count: usize) -> Vec<usize> {
        let mut order = (0..count).collect::<Vec<_>>();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if count >= 2 {
            inner.rng_used = true;
        }
        for remaining in (2..=count).rev() {
            let next = inner.rng.range_u64(remaining as u64) as usize;
            order.swap(remaining - 1, next);
        }
        order
    }

    pub fn new(config: ChaosConfig) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ChaosInner {
                rng: SplitMix64::new(config.seed),
                rate: config.fault_rate_percent,
                max_clock_jitter_us: config.max_clock_jitter_us.max(0),
                allowed: config.allowed_faults,
                next_index: 0,
                rng_used: false,
                events: Vec::new(),
            })),
        }
    }

    pub fn offer_clock_jump(&self) -> Option<i64> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.max_clock_jitter_us <= 0 {
            return None;
        }
        let idx = inner.next_index;
        inner.next_index += 1;
        let rate = inner.rate;
        let max_jitter = inner.max_clock_jitter_us as u64;
        let rolled = inner.rng.roll_percent(rate);
        let jump_us = 1 + inner.rng.range_u64(max_jitter) as i64;
        let fires = rolled && inner.allowed.as_ref().is_none_or(|set| set.contains(&idx));
        if fires {
            inner.events.push(ChaosFaultEvent {
                index: idx,
                kind: "Clock.jump".to_string(),
                detail: format!("+{jump_us}us"),
            });
            Some(jump_us)
        } else {
            None
        }
    }

    pub fn offer_fault(&self, kind: &str, detail: &str) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let idx = inner.next_index;
        inner.next_index += 1;
        let rate = inner.rate;
        let rolled = inner.rng.roll_percent(rate);
        let fires = rolled && inner.allowed.as_ref().is_none_or(|set| set.contains(&idx));
        if fires {
            inner.events.push(ChaosFaultEvent {
                index: idx,
                kind: kind.to_string(),
                detail: detail.to_string(),
            });
        }
        fires
    }

    pub fn recorded_faults(&self) -> Vec<ChaosFaultEvent> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.events.clone()
    }

    pub fn exercised(&self) -> bool {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.next_index > 0 || inner.rng_used
    }
}

pub(crate) struct ChaosRngState {
    pub(crate) rng: SplitMix64,
    pub(crate) rate: u8,
}

impl ChaosRngState {
    pub(crate) fn new(seed: u64, rate: u8) -> Self {
        Self {
            rng: SplitMix64::new(seed),
            rate,
        }
    }

    pub(crate) fn fires(&mut self) -> bool {
        self.rng.roll_percent(self.rate)
    }
}

pub(crate) struct ChaosCap {
    pub(crate) inner: mo_heap::Value,
    pub(crate) state: std::rc::Rc<std::cell::RefCell<ChaosRngState>>,
}
