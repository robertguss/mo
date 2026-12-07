use std::collections::BTreeSet;

use crate::diff::{ContractItem, ContractOutcome, PubItem};

use super::DiffAlarm;

fn is_opaque_to_open_widening(old_sig: &str, new_sig: &str) -> bool {
    (old_sig.starts_with("opaque struct") && new_sig.starts_with("open struct"))
        || (old_sig.starts_with("opaque enum") && new_sig.starts_with("open enum"))
}

fn contract_subject_base(name: &str) -> &str {
    for suffix in [".promise.", ".example.", ".test."] {
        if let Some((base, _)) = name.split_once(suffix) {
            return base;
        }
    }
    name
}

pub(super) fn check_public_api_alarms(
    old_pub: &[PubItem],
    new_pub: &[PubItem],
    old_matched: &[bool],
    changed_pub: &[(usize, usize)],
    contracts: &[ContractItem],
    alarms: &mut Vec<DiffAlarm>,
) {
    let mut flagged: BTreeSet<String> = BTreeSet::new();
    let exposed_names: BTreeSet<&str> = old_pub.iter().map(|p| p.name.as_str()).collect();
    for (i, op) in old_pub.iter().enumerate() {
        if !old_matched[i] {
            flagged.insert(op.name.clone());
            alarms.push(DiffAlarm {
                kind: "public_api_breaking",
                subject: op.name.clone(),
                detail: format!("removed exposed {} `{}`", op.kind, op.name),
            });
        }
    }
    for &(oi, ni) in changed_pub {
        let op = &old_pub[oi];
        let np = &new_pub[ni];
        if op.kind == "type" && is_opaque_to_open_widening(&op.sig, &np.sig) {
            continue;
        }
        flagged.insert(np.name.clone());
        alarms.push(DiffAlarm {
            kind: "public_api_breaking",
            subject: np.name.clone(),
            detail: format!(
                "changed exposed {} `{}`: {} -> {}",
                np.kind, np.name, op.sig, np.sig
            ),
        });
    }
    for c in contracts {
        if !matches!(
            c.outcome,
            ContractOutcome::SignatureChanged | ContractOutcome::Removed
        ) {
            continue;
        }
        let base = contract_subject_base(&c.name);
        if base.ends_with(".service") || !exposed_names.contains(base) {
            continue;
        }
        if flagged.insert(base.to_string()) {
            alarms.push(DiffAlarm {
                kind: "public_api_breaking",
                subject: base.to_string(),
                detail: format!("contract target {}: {}", c.outcome.as_str(), c.name),
            });
        }
    }
}
