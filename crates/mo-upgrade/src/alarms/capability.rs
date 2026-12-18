use std::collections::{BTreeMap, BTreeSet};

use mo_check::capability_allowed;

use crate::diff::{AttenuationArg, AttenuationCall, CapabilityWidening};

use super::DiffAlarm;

fn path_is_within_or_equal(child: &str, parent: &str) -> bool {
    let c = child.trim_end_matches('/');
    let p = parent.trim_end_matches('/');
    if c.contains("..") {
        return false;
    }
    c == p || c.strip_prefix(p).is_some_and(|rest| rest.starts_with('/'))
}

fn attenuation_covered_by(new_entry: &AttenuationCall, old_entry: &AttenuationCall) -> bool {
    if new_entry == old_entry {
        return true;
    }
    if new_entry.native != old_entry.native {
        return false;
    }
    match (old_entry.args.as_slice(), new_entry.args.as_slice()) {
        ([AttenuationArg::TextList(old_items)], [AttenuationArg::TextList(new_items)]) => {
            let old_set: BTreeSet<&str> = old_items.iter().map(String::as_str).collect();
            new_items.iter().all(|x| old_set.contains(x.as_str()))
        }
        ([AttenuationArg::Text(old_path)], [AttenuationArg::Text(new_path)])
            if new_entry.native.ends_with(".within") =>
        {
            path_is_within_or_equal(new_path, old_path)
        }
        ([AttenuationArg::Int(old_n)], [AttenuationArg::Int(new_n)])
            if new_entry.native.ends_with(".max_children")
                || new_entry.native.ends_with(".limit") =>
        {
            *new_n >= 0 && *new_n <= *old_n
        }
        _ => false,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "capability alarm evaluation inspects root caps, attenuations, and dependency ceilings"
)]
pub(super) fn check_capability_alarms(
    old_caps: &[String],
    added_caps: &[String],
    old_att: &[AttenuationCall],
    new_att: &[AttenuationCall],
    added_att: &[AttenuationCall],
    removed_att: &[AttenuationCall],
    dep_widened: &[CapabilityWidening],
    alarms: &mut Vec<DiffAlarm>,
) {
    for cap in added_caps {
        if !capability_allowed(old_caps, cap) {
            alarms.push(DiffAlarm {
                kind: "capability_widened",
                subject: cap.clone(),
                detail: format!("added root capability `{cap}`"),
            });
        }
    }
    for w in dep_widened {
        alarms.push(DiffAlarm {
            kind: "capability_widened",
            subject: format!("dependency.{}", w.package),
            detail: format!(
                "dependency `{}` allow ceiling widened (+[{}])",
                w.package,
                w.added.join(", ")
            ),
        });
    }

    let mut old_by_prefix: BTreeMap<&str, Vec<&AttenuationCall>> = BTreeMap::new();
    for a in old_att {
        old_by_prefix.entry(a.native.as_str()).or_default().push(a);
    }
    let mut new_by_prefix: BTreeMap<&str, Vec<&AttenuationCall>> = BTreeMap::new();
    for a in new_att {
        new_by_prefix.entry(a.native.as_str()).or_default().push(a);
    }

    for add in added_att {
        let prefix = add.native.as_str();
        if let Some(old_list) = old_by_prefix.get(prefix)
            && !old_list.iter().any(|old| attenuation_covered_by(add, old))
        {
            alarms.push(DiffAlarm {
                kind: "capability_widened",
                subject: prefix.to_string(),
                detail: format!("attenuation widened: added {}", add.display),
            });
        }
    }

    for rem in removed_att {
        let prefix = rem.native.as_str();
        let replaced_by_narrower = added_att.iter().any(|add| attenuation_covered_by(add, rem));
        let new_count = new_by_prefix.get(prefix).map_or(0, Vec::len);
        let old_count = old_by_prefix.get(prefix).map_or(0, Vec::len);
        if !replaced_by_narrower && new_count < old_count {
            alarms.push(DiffAlarm {
                kind: "capability_widened",
                subject: prefix.to_string(),
                detail: format!("attenuation removed: {}", rem.display),
            });
        }
    }
}
