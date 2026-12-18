use std::collections::{BTreeMap, BTreeSet};

use mo_base::{DiagBag, SourceMap, Span};
use mo_bytecode::load as load_bytecode;
use mo_check::{
    CheckedFuncId, CheckedProgram, CheckedSpec, CheckedSpecKind, LibraryMode, LoadOptions,
    ModuleId, check_program, load_bundle_with_template,
};
use mo_codegen::compile_services;
use mo_def::ErrorCode;
use mo_def::limits::{MO_CLI_ANCHOR_INSTRUCTIONS, MO_CLI_CHECK_SIZE};
use mo_lower::lower_test_services;
use mo_syntax::lexer::lex_tokens;
use mo_syntax::{NodeId, SyntaxKind, SyntaxTree, TokenKind};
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

fn unwrap_group(tree: &SyntaxTree, mut id: NodeId) -> NodeId {
    while tree.node(id).kind == SyntaxKind::Group {
        let Some(inner) = tree.node(id).children.first().copied().flatten() else {
            break;
        };
        id = inner;
    }
    id
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn ast_fingerprint_into(tree: &SyntaxTree, id: NodeId, out: &mut Vec<u8>) {
    let nid = unwrap_group(tree, id);
    let node = tree.node(nid);
    out.push(node.kind as u8);
    out.push(node.token as u8);
    match tree.node_text(nid) {
        Some(bytes) => {
            out.push(1);
            push_u32(out, bytes.len() as u32);
            out.extend_from_slice(bytes);
        }
        None => out.push(0),
    }
    push_u32(out, node.children.len() as u32);
    for child in &node.children {
        match child {
            Some(cid) => {
                out.push(1);
                ast_fingerprint_into(tree, *cid, out);
            }
            None => out.push(0),
        }
    }
}

fn ast_fingerprint(tree: &SyntaxTree, id: NodeId) -> Vec<u8> {
    let mut out = Vec::new();
    ast_fingerprint_into(tree, id, &mut out);
    out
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

fn promise_condition_fps(prog: &CheckedProgram, sp: &CheckedSpec) -> Vec<Vec<u8>> {
    let tree = &prog.modules.module(sp.module).syntax.tree;
    sp.conditions
        .iter()
        .map(|c| ast_fingerprint(tree, sp.body.expr(c.expression).syntax))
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

fn anchor_fingerprint(prog: &CheckedProgram, anchor: &CheckedSpec) -> Vec<u8> {
    ast_fingerprint(
        &prog.modules.module(anchor.module).syntax.tree,
        anchor.syntax,
    )
}

fn lex_fragment_tokens(text: &str) -> Vec<(TokenKind, usize, usize)> {
    let mut sm = SourceMap::new();
    let Ok(fid) = sm.add_bytes(b"<fragment>".to_vec(), text.as_bytes().to_vec()) else {
        return Vec::new();
    };
    let Some(sf) = sm.get(fid) else {
        return Vec::new();
    };
    lex_tokens(sf, fid, MO_CLI_CHECK_SIZE as usize)
        .into_iter()
        .map(|tok| (tok.kind, tok.span.start as usize, tok.span.end as usize))
        .collect()
}

fn find_promise_end_offset(prom_slice: &str) -> Option<usize> {
    let tokens = lex_fragment_tokens(prom_slice);
    tokens
        .into_iter()
        .rev()
        .find(|(kind, _, _)| *kind == TokenKind::End)
        .map(|(_, start, _)| start)
}

fn rewrite_param_labels(line: &str, old_params: &[String], new_params: &[String]) -> String {
    if old_params.len() != new_params.len() {
        return line.to_string();
    }
    let mut rename_map: BTreeMap<&str, &str> = BTreeMap::new();
    for (op, np) in old_params.iter().zip(new_params.iter()) {
        if op != np && !op.is_empty() && !np.is_empty() {
            rename_map.insert(op.as_str(), np.as_str());
        }
    }
    if rename_map.is_empty() {
        return line.to_string();
    }
    let tokens: Vec<(TokenKind, usize, usize)> = lex_fragment_tokens(line)
        .into_iter()
        .filter(|(k, _, _)| *k != TokenKind::Nl)
        .collect();
    let mut edits: Vec<(usize, usize, &str)> = Vec::new();
    for i in 0..tokens.len() {
        let (kind, start, end) = tokens[i];
        if kind == TokenKind::Name
            && tokens
                .get(i + 1)
                .is_some_and(|(next_k, _, _)| *next_k == TokenKind::Colon)
            && let Some(ident) = line.get(start..end)
            && let Some(&replacement) = rename_map.get(ident)
        {
            edits.push((start, end, replacement));
        }
    }
    if edits.is_empty() {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len());
    let mut cursor = 0usize;
    for (start, end, replacement) in edits {
        if start >= cursor && end <= line.len() {
            out.push_str(&line[cursor..start]);
            out.push_str(replacement);
            cursor = end;
        }
    }
    out.push_str(&line[cursor..]);
    out
}

fn function_param_names(prog: &CheckedProgram, fid: CheckedFuncId) -> Vec<String> {
    let f = prog.function(fid);
    f.parameters
        .iter()
        .map(|&bid| f.body.binding(bid).name.clone())
        .collect()
}

fn modules_with_changed_defs(old_p: &CheckedProgram, new_p: &CheckedProgram) -> BTreeSet<String> {
    let collect = |p: &CheckedProgram| -> BTreeMap<String, BTreeMap<String, Vec<u8>>> {
        let mut by_mod: BTreeMap<String, BTreeMap<String, Vec<u8>>> = BTreeMap::new();
        for (idx, f) in p.functions.iter().enumerate() {
            let sym = p.interfaces.symbol(f.symbol);
            let m = p.modules.module(sym.module);
            if is_ignored_module(m) || m.is_black_box_test {
                continue;
            }
            let fp = ast_fingerprint(&m.syntax.tree, sym.declaration);
            by_mod
                .entry(m.name.clone())
                .or_default()
                .insert(fn_key(p, CheckedFuncId(idx as u32)), fp);
        }
        for c in &p.constants {
            let sym = p.interfaces.symbol(c.symbol);
            let m = p.modules.module(sym.module);
            if is_ignored_module(m) || m.is_black_box_test {
                continue;
            }
            let fp = ast_fingerprint(&m.syntax.tree, sym.declaration);
            by_mod
                .entry(m.name.clone())
                .or_default()
                .insert(format!("const:{}.{}", m.name, sym.name), fp);
        }
        by_mod
    };
    let old_defs = collect(old_p);
    let new_defs = collect(new_p);
    let mut changed = BTreeSet::new();
    for (mname, omap) in &old_defs {
        if new_defs.get(mname) != Some(omap) {
            changed.insert(mname.clone());
        }
    }
    changed
}

struct ForbidsSpliceReport {
    accepted: Vec<String>,
    unverified: Vec<(String, &'static str)>,
}

impl ForbidsSpliceReport {
    fn empty() -> Self {
        Self {
            accepted: Vec::new(),
            unverified: Vec::new(),
        }
    }

    fn all_unverified(forbids_lines: &[String], reason: &'static str) -> Self {
        Self {
            accepted: Vec::new(),
            unverified: forbids_lines
                .iter()
                .map(|line| (normalize_ws(line), reason))
                .collect(),
        }
    }
}

fn test_old_forbids_against_new_promise(
    new_s: &Side,
    new_p: &CheckedProgram,
    new_prom_mod: ModuleId,
    new_prom_span: Span,
    forbids_lines: &[String],
    library: &LibraryMode,
) -> ForbidsSpliceReport {
    if forbids_lines.is_empty() {
        return ForbidsSpliceReport::empty();
    }
    let Some(sf) = new_s.sources.get(new_prom_span.file) else {
        return ForbidsSpliceReport::all_unverified(forbids_lines, "missing promise source file");
    };
    let Ok(orig_text) = std::str::from_utf8(sf.bytes()) else {
        return ForbidsSpliceReport::all_unverified(forbids_lines, "promise source is not UTF-8");
    };
    let end_pos = new_prom_span.end as usize;
    let start_pos = new_prom_span.start as usize;
    if start_pos >= end_pos || end_pos > orig_text.len() {
        return ForbidsSpliceReport::all_unverified(forbids_lines, "invalid promise span");
    }
    let prom_slice = &orig_text[start_pos..end_pos];
    let Some(end_rel) = find_promise_end_offset(prom_slice) else {
        return ForbidsSpliceReport::all_unverified(
            forbids_lines,
            "could not locate closing end token for promise",
        );
    };
    let insert_at = start_pos + end_rel;
    let has_upgrade_old = new_p
        .modules
        .modules
        .iter()
        .any(|m| m.name == "UpgradeOld" || m.name.starts_with("UpgradeOld."));

    let mut report = ForbidsSpliceReport::empty();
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
            report
                .unverified
                .push((normalize_ws(line), "spliced module failed to parse/load"));
            continue;
        };
        let Some(prog) = check_program(Some(&synth_sources), set, &mut synth_diags)
            .filter(|_| !synth_diags.has_any())
        else {
            report
                .unverified
                .push((normalize_ws(line), "spliced anchor failed type checking"));
            continue;
        };
        let Some(lowered) = lower_test_services(&prog, Some(&synth_sources), &mut synth_diags)
            .filter(|_| !synth_diags.has_any())
        else {
            report
                .unverified
                .push((normalize_ws(line), "spliced anchor failed lowering"));
            continue;
        };
        let svcs = (!lowered.services.items.is_empty()).then_some(&lowered.services);
        let Some(wire) = compile_services(&lowered.arena, &lowered.program, svcs, &mut synth_diags)
            .filter(|_| !synth_diags.has_any())
        else {
            report
                .unverified
                .push((normalize_ws(line), "spliced anchor failed bytecode compile"));
            continue;
        };
        let Ok(bc) = load_bytecode(&wire) else {
            report
                .unverified
                .push((normalize_ws(line), "spliced bytecode failed verification"));
            continue;
        };
        let Ok(image) = Image::init_bounded(bc, Limits::default(), MO_CLI_ANCHOR_INSTRUCTIONS)
        else {
            report
                .unverified
                .push((normalize_ws(line), "spliced VM image failed initialization"));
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
            report.accepted.push(normalize_ws(line));
        }
    }
    report
}

fn is_trivial_assert_cond(tree: &SyntaxTree, id: NodeId) -> bool {
    let nid = unwrap_group(tree, id);
    let node = tree.node(nid);
    match node.kind {
        SyntaxKind::True => true,
        SyntaxKind::Not => node
            .children
            .first()
            .copied()
            .flatten()
            .is_some_and(|inner| tree.node(unwrap_group(tree, inner)).kind == SyntaxKind::False),
        SyntaxKind::Binary if node.token == TokenKind::Eq => {
            if let (Some(lhs), Some(rhs)) = (
                node.children.first().copied().flatten(),
                node.children.get(1).copied().flatten(),
            ) {
                ast_fingerprint(tree, lhs) == ast_fingerprint(tree, rhs)
            } else {
                false
            }
        }
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TestSummary {
    non_trivial_asserts: usize,
    calls: usize,
}

fn summarize_test_body(tree: &SyntaxTree, root: NodeId) -> TestSummary {
    let mut asserts = 0usize;
    let mut calls = 0usize;
    let mut stack = vec![root];
    while let Some(nid) = stack.pop() {
        let node = tree.node(nid);
        match node.kind {
            SyntaxKind::Assert => {
                if let Some(cond) = node.children.first().copied().flatten()
                    && !is_trivial_assert_cond(tree, cond)
                {
                    asserts += 1;
                }
            }
            SyntaxKind::Call => {
                calls += 1;
            }
            _ => {}
        }
        for child in node.children.iter().flatten() {
            stack.push(*child);
        }
    }
    TestSummary {
        non_trivial_asserts: asserts,
        calls,
    }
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
        let old_items: Vec<(Vec<u8>, String)> = old
            .anchors
            .iter()
            .filter(|a| a.allows == is_allows)
            .map(|a| {
                (
                    anchor_fingerprint(old.program, a),
                    anchor_text(old.program, &old.side.sources, a),
                )
            })
            .collect();
        let mut remaining_new: Vec<Vec<u8>> = new
            .anchors
            .iter()
            .filter(|a| a.allows == is_allows)
            .map(|a| anchor_fingerprint(new.program, a))
            .collect();
        for (ofp, otext) in &old_items {
            if let Some(pos) = remaining_new.iter().position(|n| n == ofp) {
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
    for slot in &mut matched {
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
                || promise_condition_fps(old_p, oprom) == promise_condition_fps(new_p, nprom)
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
            let ocond_fps = promise_condition_fps(old_p, &oprom.spec);
            let ncond_fps = promise_condition_fps(new_p, &nprom.spec);
            let all_preserved = ocond_fps.iter().all(|oc| ncond_fps.contains(oc));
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
                let report = test_old_forbids_against_new_promise(
                    new_s,
                    new_p,
                    nprom.spec.module,
                    new_prom_span,
                    &old_forbids,
                    library,
                );
                let mut emitted_forbids = false;
                for line in report.accepted {
                    emitted_forbids = true;
                    alarms.push(DiffAlarm {
                        kind: "spec_relaxed",
                        subject: format!("{key}.{}", oprom.spec.number),
                        detail: format!(
                            "edited actor promise predicate now accepts previously forbidden anchor: {line}"
                        ),
                    });
                }
                for (line, reason) in report.unverified {
                    emitted_forbids = true;
                    alarms.push(DiffAlarm {
                        kind: "spec_relaxed",
                        subject: format!("{key}.{}", oprom.spec.number),
                        detail: format!(
                            "could not verify old actor forbids anchor against edited promise ({reason}): {line}"
                        ),
                    });
                }
                if !emitted_forbids && !all_preserved {
                    let oconds = promise_conditions(&oprom.spec);
                    let nconds = promise_conditions(&nprom.spec);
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
    let mut old_tests: BTreeMap<String, Vec<(String, TestSummary)>> = BTreeMap::new();
    let mut new_tests: BTreeMap<String, Vec<(String, TestSummary)>> = BTreeMap::new();
    let mut old_examples: BTreeMap<String, Vec<(Vec<u8>, String)>> = BTreeMap::new();
    let mut new_examples: BTreeMap<String, Vec<Vec<u8>>> = BTreeMap::new();
    let mut old_promises: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut new_promises: BTreeMap<String, Vec<usize>> = BTreeMap::new();

    for (idx, sp) in old_p.specs.iter().enumerate() {
        let m = old_p.modules.module(sp.module);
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
                let summary = summarize_test_body(&m.syntax.tree, sp.syntax);
                old_tests.entry(mname).or_default().push((label, summary));
            }
            CheckedSpecKind::Example => {
                if let Some(fid) = sp.subject {
                    let span = m.syntax.tree.node(sp.syntax).span;
                    let fp = ast_fingerprint(&m.syntax.tree, sp.syntax);
                    let body = raw_slice(&old_s.sources, span)
                        .map(|t| normalize_ws(&t))
                        .unwrap_or_else(|| format!("example #{}", sp.number));
                    old_examples
                        .entry(fn_key(old_p, fid))
                        .or_default()
                        .push((fp, body));
                }
            }
            CheckedSpecKind::Promise => {
                if let Some(fid) = sp.subject {
                    old_promises
                        .entry(fn_key(old_p, fid))
                        .or_default()
                        .push(idx);
                }
            }
            CheckedSpecKind::Anchor => {}
        }
    }

    for (idx, sp) in new_p.specs.iter().enumerate() {
        let m = new_p.modules.module(sp.module);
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
                let summary = summarize_test_body(&m.syntax.tree, sp.syntax);
                new_tests.entry(mname).or_default().push((label, summary));
            }
            CheckedSpecKind::Example => {
                if let Some(fid) = sp.subject {
                    let fp = ast_fingerprint(&m.syntax.tree, sp.syntax);
                    new_examples.entry(fn_key(new_p, fid)).or_default().push(fp);
                }
            }
            CheckedSpecKind::Promise => {
                if let Some(fid) = sp.subject {
                    new_promises
                        .entry(fn_key(new_p, fid))
                        .or_default()
                        .push(idx);
                }
            }
            CheckedSpecKind::Anchor => {}
        }
    }

    for (mname, olist) in &old_tests {
        let mut remaining = new_tests.get(mname).cloned().unwrap_or_default();
        for (label, osum) in olist {
            if let Some(pos) = remaining.iter().position(|(x, _)| x == label) {
                let (_, nsum) = remaining.remove(pos);
                if osum.non_trivial_asserts > 0
                    && nsum.non_trivial_asserts < osum.non_trivial_asserts
                {
                    alarms.push(DiffAlarm {
                        kind: "spec_relaxed",
                        subject: format!("{mname}.test"),
                        detail: format!(
                            "test `{label}` weakened: non-trivial assertions dropped from {} to {}",
                            osum.non_trivial_asserts, nsum.non_trivial_asserts
                        ),
                    });
                } else if osum.non_trivial_asserts == 0
                    && nsum.non_trivial_asserts == 0
                    && osum.calls > 0
                    && nsum.calls == 0
                {
                    alarms.push(DiffAlarm {
                        kind: "spec_relaxed",
                        subject: format!("{mname}.test"),
                        detail: format!("test `{label}` body was gutted"),
                    });
                }
            } else {
                alarms.push(DiffAlarm {
                    kind: "spec_deleted",
                    subject: format!("{mname}.test"),
                    detail: format!("test `{label}` was removed"),
                });
            }
        }
    }

    for (fkey, olist) in &old_examples {
        let mut remaining = new_examples.get(fkey).cloned().unwrap_or_default();
        for (ofp, ex) in olist {
            if let Some(pos) = remaining.iter().position(|x| x == ofp) {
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

    let changed_mods = modules_with_changed_defs(old_p, new_p);

    for (fkey, old_idxs) in &old_promises {
        let new_idxs = new_promises.get(fkey).map(Vec::as_slice).unwrap_or(&[]);
        let pairs = match_promise_pairs(old_idxs, new_idxs, |&oi, &ni| {
            let osp = &old_p.specs[oi];
            let nsp = &new_p.specs[ni];
            (osp.wording.is_some() && osp.wording == nsp.wording)
                || promise_condition_fps(old_p, osp) == promise_condition_fps(new_p, nsp)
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

            let ocond_fps = promise_condition_fps(old_p, osp);
            let ncond_fps = promise_condition_fps(new_p, nsp);
            let all_preserved = ocond_fps.iter().all(|oc| ncond_fps.contains(oc));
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
                let report = test_old_forbids_against_new_promise(
                    new_s,
                    new_p,
                    nsp.module,
                    new_prom_span,
                    &old_forbids,
                    library,
                );
                let mut emitted_forbids = false;
                for line in report.accepted {
                    emitted_forbids = true;
                    alarms.push(DiffAlarm {
                        kind: "spec_relaxed",
                        subject: format!("{fkey}.promise.{}", osp.number),
                        detail: format!(
                            "edited promise predicate now accepts previously forbidden anchor: {line}"
                        ),
                    });
                }
                for (line, reason) in report.unverified {
                    emitted_forbids = true;
                    alarms.push(DiffAlarm {
                        kind: "spec_relaxed",
                        subject: format!("{fkey}.promise.{}", osp.number),
                        detail: format!(
                            "could not verify old forbids anchor against edited promise ({reason}): {line}"
                        ),
                    });
                }
                if !emitted_forbids && !all_preserved {
                    let oconds = promise_conditions(osp);
                    let nconds = promise_conditions(nsp);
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
