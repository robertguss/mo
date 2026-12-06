use std::collections::BTreeSet;

pub(crate) const CHAOS_RATES: [u8; 4] = [15, 25, 35, 50];
pub(crate) const MAX_SHRINK_ATTEMPTS: usize = 64;

pub(crate) fn shrink_chaos_faults(
    reproduces: &mut dyn FnMut(&BTreeSet<usize>) -> bool,
    fired: &[usize],
) -> Vec<usize> {
    let mut current: BTreeSet<usize> = fired.iter().copied().collect();
    let mut attempts = 0usize;
    loop {
        if current.is_empty() || attempts >= MAX_SHRINK_ATTEMPTS {
            break;
        }
        let mut reduced = false;
        let snapshot: Vec<usize> = current.iter().copied().collect();
        for idx in snapshot {
            if attempts >= MAX_SHRINK_ATTEMPTS {
                break;
            }
            let mut trial = current.clone();
            trial.remove(&idx);
            attempts += 1;
            if reproduces(&trial) {
                current = trial;
                reduced = true;
                break;
            }
        }
        if !reduced {
            break;
        }
    }
    current.iter().copied().collect()
}

pub(crate) fn shrink_ddmin(
    reproduces: &mut dyn FnMut(&BTreeSet<usize>) -> bool,
    fired: &[usize],
) -> Vec<usize> {
    if fired.is_empty() {
        return Vec::new();
    }
    let empty = BTreeSet::new();
    if reproduces(&empty) {
        return Vec::new();
    }
    let mut current: Vec<usize> = fired.to_vec();
    let mut attempts = 1usize;
    let mut granularity = 2usize;
    while current.len() > 1 && attempts < MAX_SHRINK_ATTEMPTS {
        let chunk_size = current.len().div_ceil(granularity);
        let mut reduced = false;
        let mut start = 0usize;
        while start < current.len() && attempts < MAX_SHRINK_ATTEMPTS {
            let end = (start + chunk_size).min(current.len());
            let mut trial = BTreeSet::new();
            for &idx in &current[..start] {
                trial.insert(idx);
            }
            for &idx in &current[end..] {
                trial.insert(idx);
            }
            attempts += 1;
            if reproduces(&trial) {
                current = trial.into_iter().collect();
                granularity = (granularity - 1).max(2);
                reduced = true;
                break;
            }
            start = end;
        }
        if !reduced {
            if granularity >= current.len() {
                break;
            }
            granularity = (granularity * 2).min(current.len());
        }
    }
    current
}
