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
