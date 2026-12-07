use std::collections::{BTreeMap, BTreeSet};

use mo_base::{DiagBag, SourceMap, Span};
use mo_bytecode::load as load_bytecode;
use mo_check::{
    CheckedFuncId, CheckedProgram, CheckedSpec, CheckedSpecKind, LibraryMode, LoadOptions,
    ModuleId, check_program, load_bundle_with_template,
};
use mo_codegen::compile_services;
use mo_core::check_program_services;
use mo_def::ErrorCode;
use mo_def::limits::{MO_CLI_ANCHOR_INSTRUCTIONS, MO_CLI_CHECK_SIZE};
use mo_lower::lower_test_services;
use mo_test::anchors::check_anchors;
use mo_vm::{Image, Limits};

use crate::diff::Side;

use super::DiffAlarm;

fn is_ignored_module(m: &mo_check::LoadedModule) -> bool {
    m.library || m.name == "UpgradeOld" || m.name.starts_with("UpgradeOld.")
}

fn normalize_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn raw_slice(sources: &SourceMap, span: Span) -> Option<String> {
    let sf = sources.get(span.file)?;
    let bytes = sf.bytes().get(span.start as usize..span.end as usize)?;
    std::str::from_utf8(bytes).ok().map(str::to_string)
}

fn fn_key(prog: &CheckedProgram, fid: CheckedFuncId) -> String {
    let f = prog.function(fid);
    let sym = prog.interfaces.symbol(f.symbol);
    let m = prog.modules.module(sym.module);
    if let Some(recv) = sym.receiver {
        let rsym = prog
            .interfaces
            .symbol(mo_check::SymRef::new(sym.module, recv));
        format!("{}.{}@{}", m.name, sym.name, rsym.name)
    } else {
        format!("{}.{}", m.name, sym.name)
    }
}

fn promise_conditions(sp: &CheckedSpec) -> Vec<String> {
    sp.conditions
        .iter()
        .map(|c| normalize_ws(&String::from_utf8_lossy(&c.text.bytes)))
        .collect()
}

fn anchor_text(prog: &CheckedProgram, sources: &SourceMap, anchor: &CheckedSpec) -> String {
    let span = prog
        .modules
        .module(anchor.module)
        .syntax
        .tree
        .node(anchor.syntax)
        .span;
    raw_slice(sources, span)
        .map(|s| normalize_ws(&s))
        .unwrap_or_default()
}

fn rewrite_param_labels(line: &str, old_params: &[String], new_params: &[String]) -> String {
    if old_params.len() != new_params.len() {
        return line.to_string();
    }
    let mut out = line.to_string();
    for (op, np) in old_params.iter().zip(new_params.iter()) {
        if op != np && !op.is_empty() && !np.is_empty() {
            let from = format!("{op}:");
            let to = format!("{np}:");
            out = out.replace(&from, &to);
        }
    }
    out
}

fn function_param_names(prog: &CheckedProgram, fid: CheckedFuncId) -> Vec<String> {
    let f = prog.function(fid);
    f.parameters
        .iter()
        .map(|&bid| f.body.binding(bid).name.clone())
        .collect()
}

fn modules_with_changed_defs(
    old_s: &Side,
    old_p: &CheckedProgram,
    new_s: &Side,
    new_p: &CheckedProgram,
) -> BTreeSet<String> {
    let collect = |s: &Side, p: &CheckedProgram| -> BTreeMap<String, BTreeMap<String, String>> {
        let mut by_mod: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        for (idx, f) in p.functions.iter().enumerate() {
            let sym = p.interfaces.symbol(f.symbol);
            let m = p.modules.module(sym.module);
            if is_ignored_module(m) || m.is_black_box_test {
                continue;
            }
            let text = raw_slice(&s.sources, sym.declaration_span)
                .map(|t| normalize_ws(&t))
                .unwrap_or_default();
            by_mod
                .entry(m.name.clone())
                .or_default()
                .insert(fn_key(p, CheckedFuncId(idx as u32)), text);
        }
        for c in &p.constants {
            let sym = p.interfaces.symbol(c.symbol);
            let m = p.modules.module(sym.module);
            if is_ignored_module(m) || m.is_black_box_test {
                continue;
            }
            let text = raw_slice(&s.sources, sym.declaration_span)
                .map(|t| normalize_ws(&t))
                .unwrap_or_default();
            by_mod
                .entry(m.name.clone())
                .or_default()
                .insert(format!("const:{}.{}", m.name, sym.name), text);
        }
        by_mod
    };
    let old_defs = collect(old_s, old_p);
    let new_defs = collect(new_s, new_p);
    let mut changed = BTreeSet::new();
    for (mname, omap) in &old_defs {
        if new_defs.get(mname) != Some(omap) {
            changed.insert(mname.clone());
        }
    }
    changed
}

fn test_old_forbids_against_new_promise(
    new_s: &Side,
    new_p: &CheckedProgram,
    new_prom_mod: ModuleId,
    new_prom_span: Span,
    forbids_lines: &[String],
    library: &LibraryMode,
) -> Vec<String> {
    if forbids_lines.is_empty() {
        return Vec::new();
    }
    let Some(sf) = new_s.sources.get(new_prom_span.file) else {
        return Vec::new();
    };
    let Ok(orig_text) = std::str::from_utf8(sf.bytes()) else {
        return Vec::new();
    };
    let end_pos = new_prom_span.end as usize;
    let start_pos = new_prom_span.start as usize;
    if start_pos >= end_pos || end_pos > orig_text.len() {
        return Vec::new();
    }
    let prom_slice = &orig_text[start_pos..end_pos];
    let Some(end_rel) = prom_slice.rfind("end") else {
        return Vec::new();
    };
    let insert_at = start_pos + end_rel;
    let has_upgrade_old = new_p
        .modules
        .modules
        .iter()
        .any(|m| m.name == "UpgradeOld" || m.name.starts_with("UpgradeOld."));

    let mut accepted = Vec::new();
    for line in forbids_lines {
        let insertion = format!("\n    {line}\n");
        let insert_end = insert_at + insertion.len();
        let mut patched = String::with_capacity(orig_text.len() + insertion.len());
        patched.push_str(&orig_text[..insert_at]);
        patched.push_str(&insertion);
        patched.push_str(&orig_text[insert_at..]);

        let mut synth_sources = SourceMap::new();
        let mut patched_file_id: Option<u32> = None;
        for m in &new_p.modules.modules {
            if m.library {
                continue;
            }
            let Some(msf) = new_s.sources.get(m.file) else {
                continue;
            };
            let bytes = if m.id == new_prom_mod {
                patched.as_bytes().to_vec()
            } else {
                msf.bytes().to_vec()
            };
            if let Ok(fid) = synth_sources.add_bytes(msf.path_lossy().as_bytes().to_vec(), bytes)
                && m.id == new_prom_mod
            {
                patched_file_id = Some(fid);
            }
        }

        let mut synth_diags = DiagBag::new();
        let load_opts = LoadOptions {
            library: library.clone(),
            upgrade: has_upgrade_old,
            syntax_arena_limit: MO_CLI_CHECK_SIZE as usize,
        };
        let Some(set) = load_bundle_with_template(
            &mut synth_sources,
            Some(&new_p.modules),
            &load_opts,
            &mut synth_diags,
        )
        .filter(|_| !synth_diags.has_any()) else {
            continue;
        };
        let Some(prog) = check_program(Some(&synth_sources), set, &mut synth_diags)
            .filter(|_| !synth_diags.has_any())
        else {
            continue;
        };
        let Some(lowered) = lower_test_services(&prog, Some(&synth_sources), &mut synth_diags)
            .filter(|_| !synth_diags.has_any())
        else {
            continue;
        };
        let svcs = (!lowered.services.items.is_empty()).then_some(&lowered.services);
        if !check_program_services(&lowered.arena, &lowered.program, svcs, &mut synth_diags)
            || synth_diags.has_any()
        {
            continue;
        }
        let Some(wire) = compile_services(&lowered.arena, &lowered.program, svcs, &mut synth_diags)
            .filter(|_| !synth_diags.has_any())
        else {
            continue;
        };
        let Ok(bc) = load_bytecode(&wire) else {
            continue;
        };
        let Ok(image) = Image::init_bounded(bc, Limits::default(), MO_CLI_ANCHOR_INSTRUCTIONS)
        else {
            continue;
        };
        let mut anchor_diags = DiagBag::new();
        let _ = check_anchors(
            &image,
            Limits::default(),
            &synth_sources,
            &prog,
            &mut anchor_diags,
        );
        let spliced_hit = anchor_diags.items().iter().any(|d| {
            d.code == ErrorCode::ToolAnchor
                && d.message.as_str_lossy().contains("forbids")
                && patched_file_id.is_some_and(|pf| d.primary.span.file == pf)
                && (d.primary.span.start as usize) >= insert_at
                && (d.primary.span.end as usize) <= insert_end
        });
        if spliced_hit {
            accepted.push(normalize_ws(line));
        }
    }
    accepted
}

struct AnchorSide<'a> {
    side: &'a Side,
    program: &'a CheckedProgram,
    anchors: &'a [&'a CheckedSpec],
}

fn check_anchor_deletions(
    subject: &str,
    old: &AnchorSide<'_>,
    new: &AnchorSide<'_>,
    alarms: &mut Vec<DiffAlarm>,
) -> bool {
    let mut forbids_changed = false;
    for is_allows in [true, false] {
        let kind_label = if is_allows { "allows" } else { "forbids" };
        let old_texts: Vec<String> = old
            .anchors
            .iter()
            .filter(|a| a.allows == is_allows)
            .map(|a| anchor_text(old.program, &old.side.sources, a))
            .collect();
        let mut remaining_new: Vec<String> = new
            .anchors
            .iter()
            .filter(|a| a.allows == is_allows)
            .map(|a| anchor_text(new.program, &new.side.sources, a))
            .collect();
        for otext in &old_texts {
            if let Some(pos) = remaining_new.iter().position(|n| n == otext) {
                remaining_new.remove(pos);
            } else {
                if !is_allows {
                    forbids_changed = true;
                }
                alarms.push(DiffAlarm {
                    kind: "spec_deleted",
                    subject: subject.to_string(),
                    detail: format!("{kind_label} anchor was removed or altered: {otext}"),
                });
            }
        }
    }
    forbids_changed
}

fn match_promise_pairs<T, F>(old_items: &[T], new_items: &[T], same_key: F) -> Vec<Option<usize>>
where
    F: Fn(&T, &T) -> bool,
{
    let mut matched: Vec<Option<usize>> = vec![None; old_items.len()];
    let mut used_new = vec![false; new_items.len()];
    for (oi, o) in old_items.iter().enumerate() {
        if let Some((ni, _)) = new_items
            .iter()
            .enumerate()
            .find(|(pos, n)| !used_new[*pos] && same_key(o, n))
        {
            matched[oi] = Some(ni);
            used_new[ni] = true;
        }
    }
    for (oi, slot) in matched.iter_mut().enumerate() {
        let _ = oi;
        if slot.is_none()
            && let Some(ni) = used_new.iter().position(|u| !*u)
        {
            *slot = Some(ni);
            used_new[ni] = true;
        }
    }
    matched
}

fn service_promise_key(prog: &CheckedProgram, svc_idx: usize, p_idx: usize) -> String {
    let svc = &prog.services[svc_idx];
    let mname = &prog.modules.module(svc.module).name;
    let aname = &prog.interfaces.symbol(svc.actor_symbol).name;
    let prom = &svc.promises[p_idx];
    match prom.tool {
        None => format!("{mname}.{aname}.service.promise"),
        Some(tidx) => {
            let tname = &prog
                .interfaces
                .symbol(prog.function(svc.tools[tidx as usize].function).symbol)
                .name;
            format!("{mname}.{aname}.service.promise.on.{tname}")
        }
    }
}

fn check_service_spec_alarms(
    old_s: &Side,
    old_p: &CheckedProgram,
    new_s: &Side,
    new_p: &CheckedProgram,
    changed_mods: &BTreeSet<String>,
    library: &LibraryMode,
    alarms: &mut Vec<DiffAlarm>,
) {
    let mut old_by_key: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    let mut new_by_key: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    for (sidx, svc) in old_p.services.iter().enumerate() {
        if is_ignored_module(old_p.modules.module(svc.module)) {
            continue;
        }
        for pidx in 0..svc.promises.len() {
            old_by_key
                .entry(service_promise_key(old_p, sidx, pidx))
                .or_default()
                .push((sidx, pidx));
        }
    }
    for (sidx, svc) in new_p.services.iter().enumerate() {
        if is_ignored_module(new_p.modules.module(svc.module)) {
            continue;
        }
        for pidx in 0..svc.promises.len() {
            new_by_key
                .entry(service_promise_key(new_p, sidx, pidx))
                .or_default()
                .push((sidx, pidx));
        }
    }

    for (key, olist) in &old_by_key {
        let nlist = new_by_key.get(key).map(Vec::as_slice).unwrap_or(&[]);
        let pairs = match_promise_pairs(olist, nlist, |&(os, op), &(ns, np)| {
            let oprom = &old_p.services[os].promises[op].spec;
            let nprom = &new_p.services[ns].promises[np].spec;
            (oprom.wording.is_some() && oprom.wording == nprom.wording)
                || promise_conditions(oprom) == promise_conditions(nprom)
        });
        for (idx, &(os, op)) in olist.iter().enumerate() {
            let oprom = &old_p.services[os].promises[op];
            let Some(npos) = pairs[idx] else {
                alarms.push(DiffAlarm {
                    kind: "spec_deleted",
                    subject: format!("{key}.{}", oprom.spec.number),
                    detail: "actor promise was removed".to_string(),
                });
                continue;
            };
            let (ns, np) = nlist[npos];
            let nprom = &new_p.services[ns].promises[np];
            let old_refs: Vec<&CheckedSpec> = oprom.anchors.iter().collect();
            let new_refs: Vec<&CheckedSpec> = nprom.anchors.iter().collect();
            let forbids_changed = check_anchor_deletions(
                &format!("{key}.{}", oprom.spec.number),
                &AnchorSide {
                    side: old_s,
                    program: old_p,
                    anchors: &old_refs,
                },
                &AnchorSide {
                    side: new_s,
                    program: new_p,
                    anchors: &new_refs,
                },
                alarms,
            );
            let oconds = promise_conditions(&oprom.spec);
            let nconds = promise_conditions(&nprom.spec);
            let all_preserved = oconds.iter().all(|oc| nconds.contains(oc));
            let mod_changed = changed_mods.contains(&new_p.modules.module(nprom.spec.module).name);
            if !all_preserved || forbids_changed || mod_changed {
                let old_forbids: Vec<String> = oprom
                    .anchors
                    .iter()
                    .filter(|a| !a.allows)
                    .filter_map(|a| {
                        let span = old_p
                            .modules
                            .module(a.module)
                            .syntax
                            .tree
                            .node(a.syntax)
                            .span;
                        raw_slice(&old_s.sources, span)
                    })
                    .collect();
                let new_prom_span = new_p
                    .modules
                    .module(nprom.spec.module)
                    .syntax
                    .tree
                    .node(nprom.spec.syntax)
                    .span;
                let accepted = test_old_forbids_against_new_promise(
                    new_s,
                    new_p,
                    nprom.spec.module,
                    new_prom_span,
                    &old_forbids,
                    library,
                );
                if !accepted.is_empty() {
                    for line in accepted {
                        alarms.push(DiffAlarm {
                            kind: "spec_relaxed",
                            subject: format!("{key}.{}", oprom.spec.number),
                            detail: format!(
                                "edited actor promise predicate now accepts previously forbidden anchor: {line}"
                            ),
                        });
                    }
                } else if !all_preserved {
                    alarms.push(DiffAlarm {
                        kind: "spec_relaxed",
                        subject: format!("{key}.{}", oprom.spec.number),
                        detail: format!(
                            "actor promise predicate modified: [{}] -> [{}]",
                            oconds.join("; "),
                            nconds.join("; ")
                        ),
                    });
                }
            }
        }
    }
}

pub(super) fn check_spec_alarms(
    old_s: &Side,
    old_p: &CheckedProgram,
    new_s: &Side,
    new_p: &CheckedProgram,
    library: &LibraryMode,
    alarms: &mut Vec<DiffAlarm>,
) {
    let mut old_tests: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut new_tests: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut old_examples: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut new_examples: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut old_promises: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut new_promises: BTreeMap<String, Vec<usize>> = BTreeMap::new();

    let collect_specs = |s: &Side,
                         p: &CheckedProgram,
                         tests: &mut BTreeMap<String, Vec<String>>,
                         examples: &mut BTreeMap<String, Vec<String>>,
                         promises: &mut BTreeMap<String, Vec<usize>>| {
        for (idx, sp) in p.specs.iter().enumerate() {
            let m = p.modules.module(sp.module);
            if is_ignored_module(m) {
                continue;
            }
            let mname = m.name.clone();
            match sp.kind {
                CheckedSpecKind::Test => {
                    let label = sp
                        .wording
                        .as_deref()
                        .map(|w| String::from_utf8_lossy(w).into_owned())
                        .unwrap_or_else(|| format!("test #{}", sp.number));
                    tests.entry(mname).or_default().push(label);
                }
                CheckedSpecKind::Example => {
                    if let Some(fid) = sp.subject {
                        let span = m.syntax.tree.node(sp.syntax).span;
                        let body = raw_slice(&s.sources, span)
                            .map(|t| normalize_ws(&t))
                            .unwrap_or_else(|| format!("example #{}", sp.number));
                        examples.entry(fn_key(p, fid)).or_default().push(body);
                    }
                }
                CheckedSpecKind::Promise => {
                    if let Some(fid) = sp.subject {
                        promises.entry(fn_key(p, fid)).or_default().push(idx);
                    }
                }
                CheckedSpecKind::Anchor => {}
            }
        }
    };
    collect_specs(
        old_s,
        old_p,
        &mut old_tests,
        &mut old_examples,
        &mut old_promises,
    );
    collect_specs(
        new_s,
        new_p,
        &mut new_tests,
        &mut new_examples,
        &mut new_promises,
    );

    for (mname, olist) in &old_tests {
        let mut remaining = new_tests.get(mname).cloned().unwrap_or_default();
        for t in olist {
            if let Some(pos) = remaining.iter().position(|x| x == t) {
                remaining.remove(pos);
            } else {
                alarms.push(DiffAlarm {
                    kind: "spec_deleted",
                    subject: format!("{mname}.test"),
                    detail: format!("test `{t}` was removed"),
                });
            }
        }
    }

    for (fkey, olist) in &old_examples {
        let mut remaining = new_examples.get(fkey).cloned().unwrap_or_default();
        for ex in olist {
            if let Some(pos) = remaining.iter().position(|x| x == ex) {
                remaining.remove(pos);
            } else {
                alarms.push(DiffAlarm {
                    kind: "spec_deleted",
                    subject: format!("{fkey}.examples"),
                    detail: format!("example was removed or altered: {ex}"),
                });
            }
        }
    }

    let changed_mods = modules_with_changed_defs(old_s, old_p, new_s, new_p);

    for (fkey, old_idxs) in &old_promises {
        let new_idxs = new_promises.get(fkey).map(Vec::as_slice).unwrap_or(&[]);
        let pairs = match_promise_pairs(old_idxs, new_idxs, |&oi, &ni| {
            let osp = &old_p.specs[oi];
            let nsp = &new_p.specs[ni];
            (osp.wording.is_some() && osp.wording == nsp.wording)
                || promise_conditions(osp) == promise_conditions(nsp)
        });
        for (idx, &oi) in old_idxs.iter().enumerate() {
            let osp = &old_p.specs[oi];
            let Some(npos) = pairs[idx] else {
                alarms.push(DiffAlarm {
                    kind: "spec_deleted",
                    subject: format!("{fkey}.promise.{}", osp.number),
                    detail: "promise was removed".to_string(),
                });
                continue;
            };
            let ni = new_idxs[npos];
            let nsp = &new_p.specs[ni];

            let old_anchors: Vec<&CheckedSpec> = old_p
                .specs
                .iter()
                .filter(|a| {
                    a.kind == CheckedSpecKind::Anchor
                        && a.promise == Some(mo_check::CheckedSpecId(oi as u32))
                })
                .collect();
            let new_anchors: Vec<&CheckedSpec> = new_p
                .specs
                .iter()
                .filter(|a| {
                    a.kind == CheckedSpecKind::Anchor
                        && a.promise == Some(mo_check::CheckedSpecId(ni as u32))
                })
                .collect();

            let forbids_changed = check_anchor_deletions(
                &format!("{fkey}.promise.{}", osp.number),
                &AnchorSide {
                    side: old_s,
                    program: old_p,
                    anchors: &old_anchors,
                },
                &AnchorSide {
                    side: new_s,
                    program: new_p,
                    anchors: &new_anchors,
                },
                alarms,
            );

            let oconds = promise_conditions(osp);
            let nconds = promise_conditions(nsp);
            let all_preserved = oconds.iter().all(|oc| nconds.contains(oc));
            let mod_changed = changed_mods.contains(&new_p.modules.module(nsp.module).name);
            if !all_preserved || forbids_changed || mod_changed {
                let old_params = osp
                    .subject
                    .map(|fid| function_param_names(old_p, fid))
                    .unwrap_or_default();
                let new_params = nsp
                    .subject
                    .map(|fid| function_param_names(new_p, fid))
                    .unwrap_or_default();
                let old_forbids: Vec<String> = old_anchors
                    .iter()
                    .filter(|a| !a.allows)
                    .filter_map(|a| {
                        let span = old_p
                            .modules
                            .module(a.module)
                            .syntax
                            .tree
                            .node(a.syntax)
                            .span;
                        raw_slice(&old_s.sources, span)
                            .map(|line| rewrite_param_labels(&line, &old_params, &new_params))
                    })
                    .collect();
                let new_prom_span = new_p
                    .modules
                    .module(nsp.module)
                    .syntax
                    .tree
                    .node(nsp.syntax)
                    .span;
                let accepted = test_old_forbids_against_new_promise(
                    new_s,
                    new_p,
                    nsp.module,
                    new_prom_span,
                    &old_forbids,
                    library,
                );
                if !accepted.is_empty() {
                    for line in accepted {
                        alarms.push(DiffAlarm {
                            kind: "spec_relaxed",
                            subject: format!("{fkey}.promise.{}", osp.number),
                            detail: format!(
                                "edited promise predicate now accepts previously forbidden anchor: {line}"
                            ),
                        });
                    }
                } else if !all_preserved {
                    alarms.push(DiffAlarm {
                        kind: "spec_relaxed",
                        subject: format!("{fkey}.promise.{}", osp.number),
                        detail: format!(
                            "promise predicate modified: [{}] -> [{}]",
                            oconds.join("; "),
                            nconds.join("; ")
                        ),
                    });
                }
            }
        }
    }

    check_service_spec_alarms(old_s, old_p, new_s, new_p, &changed_mods, library, alarms);
}
