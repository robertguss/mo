use std::collections::{BTreeMap, BTreeSet};

use mo_check::capability_allowed;

use crate::diff::CapabilityWidening;

use super::DiffAlarm;

fn attenuation_prefix(entry: &str) -> &str {
    entry.split('(').next().unwrap_or(entry)
}

fn parse_string_list_items(entry: &str) -> Option<BTreeSet<String>> {
    let start = entry.find('[')?;
    let end = entry.rfind(']')?;
    if end <= start {
        return None;
    }
    let slice = &entry[start + 1..end];
    let mut set = BTreeSet::new();
    let mut cur = String::new();
    let mut in_str = false;
    let mut escaped = false;
    let mut saw_str = false;
    for ch in slice.chars() {
        if in_str {
            if escaped {
                cur.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
                set.insert(std::mem::take(&mut cur));
            } else {
                cur.push(ch);
            }
        } else if ch == '"' {
            in_str = true;
            saw_str = true;
        }
    }
    if saw_str && !in_str {
        Some(set)
    } else {
        None
    }
}

fn parse_single_string_arg(entry: &str) -> Option<String> {
    let start = entry.find('(')?;
    let end = entry.rfind(')')?;
    if end <= start {
        return None;
    }
    let inner = entry[start + 1..end].trim();
    if inner.starts_with('"') && inner.ends_with('"') && inner.len() >= 2 {
        Some(inner[1..inner.len() - 1].to_string())
    } else {
        None
    }
}

fn parse_single_int_arg(entry: &str) -> Option<i64> {
    let start = entry.find('(')?;
    let end = entry.rfind(')')?;
    if end <= start {
        return None;
    }
    entry[start + 1..end].trim().parse::<i64>().ok()
}

fn path_is_within_or_equal(child: &str, parent: &str) -> bool {
    let c = child.trim_end_matches('/');
    let p = parent.trim_end_matches('/');
    if c.contains("..") {
        return false;
    }
    c == p || c.strip_prefix(p).is_some_and(|rest| rest.starts_with('/'))
}

fn attenuation_covered_by(new_entry: &str, old_entry: &str) -> bool {
    if new_entry == old_entry {
        return true;
    }
    if attenuation_prefix(new_entry) != attenuation_prefix(old_entry) {
        return false;
    }
    if let (Some(oset), Some(nset)) = (
        parse_string_list_items(old_entry),
        parse_string_list_items(new_entry),
    ) {
        return nset.iter().all(|x| oset.contains(x));
    }
    let prefix = attenuation_prefix(new_entry);
    if prefix.ends_with(".within")
        && let (Some(op), Some(np)) = (
            parse_single_string_arg(old_entry),
            parse_single_string_arg(new_entry),
        )
    {
        return path_is_within_or_equal(&np, &op);
    }
    if (prefix.ends_with(".max_children") || prefix.ends_with(".limit"))
        && let (Some(on), Some(nn)) = (
            parse_single_int_arg(old_entry),
            parse_single_int_arg(new_entry),
        )
    {
        return nn >= 0 && nn <= on;
    }
    false
}

#[expect(
    clippy::too_many_arguments,
    reason = "capability alarm evaluation inspects root caps, attenuations, and dependency ceilings"
)]
pub(super) fn check_capability_alarms(
    old_caps: &[String],
    added_caps: &[String],
    old_att: &[String],
    new_att: &[String],
    added_att: &[String],
    removed_att: &[String],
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

    let mut old_by_prefix: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for a in old_att {
        old_by_prefix
            .entry(attenuation_prefix(a))
            .or_default()
            .push(a.as_str());
    }
    let mut new_by_prefix: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for a in new_att {
        new_by_prefix
            .entry(attenuation_prefix(a))
            .or_default()
            .push(a.as_str());
    }

    for add in added_att {
        let prefix = attenuation_prefix(add);
        if let Some(old_list) = old_by_prefix.get(prefix)
            && !old_list.iter().any(|old| attenuation_covered_by(add, old))
        {
            alarms.push(DiffAlarm {
                kind: "capability_widened",
                subject: prefix.to_string(),
                detail: format!("attenuation widened: added {add}"),
            });
        }
    }

    for rem in removed_att {
        let prefix = attenuation_prefix(rem);
        let replaced_by_narrower = added_att
            .iter()
            .any(|add| attenuation_covered_by(add, rem));
        let new_count = new_by_prefix.get(prefix).map_or(0, Vec::len);
        let old_count = old_by_prefix.get(prefix).map_or(0, Vec::len);
        if !replaced_by_narrower && new_count < old_count {
            alarms.push(DiffAlarm {
                kind: "capability_widened",
                subject: prefix.to_string(),
                detail: format!("attenuation removed: {rem}"),
            });
        }
    }
}
