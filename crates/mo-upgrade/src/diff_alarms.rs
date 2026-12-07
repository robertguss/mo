use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use mo_base::{DiagBag, SourceMap, Span};
use mo_bytecode::load as load_bytecode;
use mo_check::{
    CheckedProgram, CheckedSpec, CheckedSpecKind, LibraryMode, LoadOptions, ModuleId,
    SourceTypeKind, SymIdx, SymRef, TypeId, check_program, load_bundle_with_template,
};
use mo_codegen::compile_services;
use mo_core::check_program_services;
use mo_def::ErrorCode;
use mo_def::limits::MO_CLI_CHECK_SIZE;
use mo_heap::saved::encode_value;
use mo_host::HostContext;
use mo_lower::lower_test_services;
use mo_service::store::ServiceStore;
use mo_service::store_path::resolve_offline_actor_store;
use mo_service::upgrade::bundle::bundle_from_loaded_program;
use mo_service::upgrade::compile::compile_image_sync_for;
use mo_service::upgrade::{UpgradeReport, run_migration_state};
use mo_syntax::SyntaxKind;
use mo_test::anchors::check_anchors;
use mo_vm::{Image, Limits, Outcome, Process};

use crate::diff::{CapabilityWidening, ContractItem, ContractOutcome, PubItem, Side};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffAlarm {
    pub kind: &'static str,
    pub subject: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationRehearsalResult {
    pub attempted: bool,
    pub verified: bool,
    pub source: &'static str,
    pub migration: Option<String>,
    pub message: String,
}

fn normalize_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn raw_slice(sources: &SourceMap, span: Span) -> Option<String> {
    let sf = sources.get(span.file)?;
    let bytes = sf.bytes().get(span.start as usize..span.end as usize)?;
    std::str::from_utf8(bytes).ok().map(str::to_string)
}

fn fn_key(prog: &CheckedProgram, fid: mo_check::CheckedFuncId) -> String {
    let f = prog.function(fid);
    let sym = prog.interfaces.symbol(f.symbol);
    let m = prog.modules.module(sym.module);
    format!("{}.{}", m.name, sym.name)
}

fn promise_conditions(sp: &CheckedSpec) -> Vec<String> {
    sp.conditions
        .iter()
        .map(|c| normalize_ws(&String::from_utf8_lossy(&c.text.bytes)))
        .collect()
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

    let mut accepted = Vec::new();
    for line in forbids_lines {
        let mut patched = String::with_capacity(orig_text.len() + line.len() + 16);
        patched.push_str(&orig_text[..insert_at]);
        patched.push_str("\n    ");
        patched.push_str(line);
        patched.push('\n');
        patched.push_str(&orig_text[insert_at..]);

        let mut synth_sources = SourceMap::new();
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
            let _ = synth_sources.add_bytes(msf.path_lossy().as_bytes().to_vec(), bytes);
        }

        let mut synth_diags = DiagBag::new();
        let load_opts = LoadOptions {
            library: library.clone(),
            upgrade: false,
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
        let Ok(image) = Image::init(bc, Limits::default()) else {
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
        if anchor_diags.items().iter().any(|d| {
            d.code == ErrorCode::ToolAnchor && d.message.as_str_lossy().contains("forbids")
        }) {
            accepted.push(normalize_ws(line));
        }
    }
    accepted
}

fn check_spec_alarms(
    old_s: &Side,
    old_p: &CheckedProgram,
    new_s: &Side,
    new_p: &CheckedProgram,
    library: &LibraryMode,
    alarms: &mut Vec<DiffAlarm>,
) {
    let mut old_tests: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut new_tests: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut old_examples: BTreeMap<String, usize> = BTreeMap::new();
    let mut new_examples: BTreeMap<String, usize> = BTreeMap::new();
    let mut old_promises: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut new_promises: BTreeMap<String, Vec<usize>> = BTreeMap::new();

    for (idx, sp) in old_p.specs.iter().enumerate() {
        if old_p.modules.module(sp.module).library {
            continue;
        }
        let mname = old_p.modules.module(sp.module).name.clone();
        match sp.kind {
            CheckedSpecKind::Test => {
                let label = sp
                    .wording
                    .as_deref()
                    .map(|w| String::from_utf8_lossy(w).into_owned())
                    .unwrap_or_else(|| format!("test #{}", sp.number));
                old_tests.entry(mname).or_default().push(label);
            }
            CheckedSpecKind::Example => {
                if let Some(fid) = sp.subject {
                    *old_examples.entry(fn_key(old_p, fid)).or_default() += 1;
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
        if new_p.modules.module(sp.module).library {
            continue;
        }
        let mname = new_p.modules.module(sp.module).name.clone();
        match sp.kind {
            CheckedSpecKind::Test => {
                let label = sp
                    .wording
                    .as_deref()
                    .map(|w| String::from_utf8_lossy(w).into_owned())
                    .unwrap_or_else(|| format!("test #{}", sp.number));
                new_tests.entry(mname).or_default().push(label);
            }
            CheckedSpecKind::Example => {
                if let Some(fid) = sp.subject {
                    *new_examples.entry(fn_key(new_p, fid)).or_default() += 1;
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

    for (fkey, &ocount) in &old_examples {
        let ncount = new_examples.get(fkey).copied().unwrap_or(0);
        if ncount < ocount {
            alarms.push(DiffAlarm {
                kind: "spec_deleted",
                subject: format!("{fkey}.examples"),
                detail: format!("examples count decreased from {ocount} to {ncount}"),
            });
        }
    }

    for (fkey, old_idxs) in &old_promises {
        let new_idxs = new_promises.get(fkey).map(Vec::as_slice).unwrap_or(&[]);
        let mut used_new = vec![false; new_idxs.len()];
        for &oi in old_idxs {
            let osp = &old_p.specs[oi];
            let matched = new_idxs
                .iter()
                .enumerate()
                .find(|(pos, ni)| !used_new[*pos] && new_p.specs[**ni].wording == osp.wording)
                .or_else(|| new_idxs.iter().enumerate().find(|(pos, _)| !used_new[*pos]));
            let Some((npos, &ni)) = matched else {
                alarms.push(DiffAlarm {
                    kind: "spec_deleted",
                    subject: format!("{fkey}.promise.{}", osp.number),
                    detail: "promise was removed".to_string(),
                });
                continue;
            };
            used_new[npos] = true;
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

            check_anchor_deletions(
                &format!("{fkey}.promise.{}", osp.number),
                &old_anchors,
                &new_anchors,
                alarms,
            );

            let oconds = promise_conditions(osp);
            let nconds = promise_conditions(nsp);
            let all_preserved = oconds.iter().all(|oc| nconds.contains(oc));
            if !all_preserved {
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
                } else {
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

    check_service_spec_alarms(old_s, old_p, new_s, new_p, library, alarms);
}

fn check_anchor_deletions(
    subject: &str,
    old_anchors: &[&CheckedSpec],
    new_anchors: &[&CheckedSpec],
    alarms: &mut Vec<DiffAlarm>,
) {
    let old_allows = old_anchors.iter().filter(|a| a.allows).count();
    let new_allows = new_anchors.iter().filter(|a| a.allows).count();
    if new_allows < old_allows {
        alarms.push(DiffAlarm {
            kind: "spec_deleted",
            subject: subject.to_string(),
            detail: format!("allows anchors decreased from {old_allows} to {new_allows}"),
        });
    }
    let old_forbids = old_anchors.iter().filter(|a| !a.allows).count();
    let new_forbids = new_anchors.iter().filter(|a| !a.allows).count();
    if new_forbids < old_forbids {
        alarms.push(DiffAlarm {
            kind: "spec_deleted",
            subject: subject.to_string(),
            detail: format!("forbids anchors decreased from {old_forbids} to {new_forbids}"),
        });
    }
}

fn service_promise_key(prog: &CheckedProgram, svc_idx: usize, p_idx: usize) -> String {
    let svc = &prog.services[svc_idx];
    let mname = &prog.modules.module(svc.module).name;
    let prom = &svc.promises[p_idx];
    match prom.tool {
        None => format!("{mname}.service.promise"),
        Some(tidx) => {
            let tname = &prog
                .interfaces
                .symbol(prog.function(svc.tools[tidx as usize].function).symbol)
                .name;
            format!("{mname}.service.promise.on.{tname}")
        }
    }
}

fn check_service_spec_alarms(
    old_s: &Side,
    old_p: &CheckedProgram,
    new_s: &Side,
    new_p: &CheckedProgram,
    library: &LibraryMode,
    alarms: &mut Vec<DiffAlarm>,
) {
    let mut old_by_key: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    let mut new_by_key: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    for (sidx, svc) in old_p.services.iter().enumerate() {
        if old_p.modules.module(svc.module).library {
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
        if new_p.modules.module(svc.module).library {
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
        let mut used = vec![false; nlist.len()];
        for &(os, op) in olist {
            let oprom = &old_p.services[os].promises[op];
            let matched = nlist
                .iter()
                .enumerate()
                .find(|&(pos, &(ns, np))| {
                    !used[pos] && new_p.services[ns].promises[np].spec.wording == oprom.spec.wording
                })
                .or_else(|| nlist.iter().enumerate().find(|&(pos, _)| !used[pos]));
            let Some((npos, &(ns, np))) = matched else {
                alarms.push(DiffAlarm {
                    kind: "spec_deleted",
                    subject: format!("{key}.{}", oprom.spec.number),
                    detail: "actor promise was removed".to_string(),
                });
                continue;
            };
            used[npos] = true;
            let nprom = &new_p.services[ns].promises[np];
            let old_refs: Vec<&CheckedSpec> = oprom.anchors.iter().collect();
            let new_refs: Vec<&CheckedSpec> = nprom.anchors.iter().collect();
            check_anchor_deletions(
                &format!("{key}.{}", oprom.spec.number),
                &old_refs,
                &new_refs,
                alarms,
            );

            let oconds = promise_conditions(&oprom.spec);
            let nconds = promise_conditions(&nprom.spec);
            if !oconds.iter().all(|oc| nconds.contains(oc)) {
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
                } else {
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct WireField {
    wire_name: String,
    required: bool,
    inner_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WireTypeDef {
    Struct(BTreeMap<String, WireField>),
    Enum(BTreeMap<String, BTreeMap<String, WireField>>),
}

fn is_option_type(prog: &CheckedProgram, ty: TypeId) -> Option<TypeId> {
    let t = prog.signatures.types.get(ty);
    if t.kind == SourceTypeKind::Named
        && t.module.is_none()
        && t.name == "Option"
        && t.arguments.len() == 1
    {
        Some(t.arguments[0])
    } else {
        None
    }
}

fn wire_type_repr(prog: &CheckedProgram, ty: TypeId) -> String {
    let t = prog.signatures.types.get(ty);
    match t.kind {
        SourceTypeKind::Parameter => t.name.clone(),
        SourceTypeKind::Named => {
            let mut s = String::new();
            if let Some(mid) = t.module {
                let m = prog.modules.module(mid);
                if !m.library {
                    s.push_str(&m.name);
                    s.push('.');
                }
            }
            s.push_str(&t.name);
            if !t.arguments.is_empty() {
                s.push('(');
                for (i, &arg) in t.arguments.iter().enumerate() {
                    if i > 0 {
                        s.push_str(", ");
                    }
                    s.push_str(&wire_type_repr(prog, arg));
                }
                s.push(')');
            }
            s
        }
        SourceTypeKind::Tuple => {
            let mut s = String::from("(");
            for (i, &arg) in t.arguments.iter().enumerate() {
                if i > 0 {
                    s.push_str(", ");
                }
                s.push_str(&wire_type_repr(prog, arg));
            }
            s.push(')');
            s
        }
        SourceTypeKind::Function => "fn".to_string(),
    }
}

fn collect_fields_map(
    prog: &CheckedProgram,
    ds: &mo_check::DataSignature,
) -> BTreeMap<String, WireField> {
    let mut map = BTreeMap::new();
    for (pos, &fidx) in ds.by_index.iter().enumerate() {
        let fl = &ds.fields[fidx];
        let wire_name = fl
            .wire_key()
            .map(str::to_string)
            .unwrap_or_else(|| format!("_{pos}"));
        let (required, inner_ty) = match is_option_type(prog, fl.ty) {
            Some(inner) => (false, inner),
            None => (true, fl.ty),
        };
        map.insert(
            wire_name.clone(),
            WireField {
                wire_name,
                required,
                inner_type: wire_type_repr(prog, inner_ty),
            },
        );
    }
    map
}

fn collect_exposed_wire_schemas(prog: &CheckedProgram) -> BTreeMap<String, WireTypeDef> {
    let mut out = BTreeMap::new();
    for (midx, m) in prog.modules.modules.iter().enumerate() {
        if m.library || m.name == "UpgradeOld" || m.name.starts_with("UpgradeOld.") {
            continue;
        }
        let mid = ModuleId(midx as u32);
        let scope = prog.interfaces.scope(mid);
        for (sidx, sym) in scope.symbols.iter().enumerate() {
            if !sym.exported || !matches!(sym.decl_kind, SyntaxKind::Struct | SyntaxKind::Enum) {
                continue;
            }
            let sym_ref = SymRef::new(mid, SymIdx(sidx as u32));
            let name = format!("{}.{}", m.name, sym.name);
            if sym.decl_kind == SyntaxKind::Struct {
                if let Some((_, ds)) = prog.signatures.data_signature_by_symbol(sym_ref) {
                    out.insert(name, WireTypeDef::Struct(collect_fields_map(prog, ds)));
                }
            } else {
                let mut cases = BTreeMap::new();
                for ds in &prog.signatures.data {
                    let ds_sym = prog.interfaces.symbol(ds.symbol);
                    if ds.symbol.module == mid && ds_sym.owner == Some(SymIdx(sidx as u32)) {
                        let wire = ds.effective_case_wire(&ds_sym.name).to_string();
                        cases.insert(wire, collect_fields_map(prog, ds));
                    }
                }
                out.insert(name, WireTypeDef::Enum(cases));
            }
        }
    }
    out
}

fn compare_field_maps(
    subject: &str,
    old_fields: &BTreeMap<String, WireField>,
    new_fields: &BTreeMap<String, WireField>,
    alarms: &mut Vec<DiffAlarm>,
) {
    for (wname, of) in old_fields {
        match new_fields.get(wname) {
            None => alarms.push(DiffAlarm {
                kind: "wire_schema_breaking",
                subject: subject.to_string(),
                detail: format!("wire field `{wname}` was removed or renamed"),
            }),
            Some(nf) => {
                if !of.required && nf.required {
                    alarms.push(DiffAlarm {
                        kind: "wire_schema_breaking",
                        subject: subject.to_string(),
                        detail: format!("wire field `{wname}` narrowed from optional to required"),
                    });
                } else if of.inner_type != nf.inner_type {
                    alarms.push(DiffAlarm {
                        kind: "wire_schema_breaking",
                        subject: subject.to_string(),
                        detail: format!(
                            "wire field `{wname}` type changed from {} to {}",
                            of.inner_type, nf.inner_type
                        ),
                    });
                }
            }
        }
    }
    for (wname, nf) in new_fields {
        if !old_fields.contains_key(wname) && nf.required {
            alarms.push(DiffAlarm {
                kind: "wire_schema_breaking",
                subject: subject.to_string(),
                detail: format!("new required wire field `{wname}` added"),
            });
        }
    }
}

fn check_wire_schema_alarms(
    old_p: &CheckedProgram,
    new_p: &CheckedProgram,
    alarms: &mut Vec<DiffAlarm>,
) {
    let old_schemas = collect_exposed_wire_schemas(old_p);
    let new_schemas = collect_exposed_wire_schemas(new_p);
    for (name, odef) in &old_schemas {
        let Some(ndef) = new_schemas.get(name) else {
            alarms.push(DiffAlarm {
                kind: "wire_schema_breaking",
                subject: name.clone(),
                detail: "exposed wire type was removed".to_string(),
            });
            continue;
        };
        match (odef, ndef) {
            (WireTypeDef::Struct(of), WireTypeDef::Struct(nf)) => {
                compare_field_maps(name, of, nf, alarms);
            }
            (WireTypeDef::Enum(oc), WireTypeDef::Enum(nc)) => {
                for (cname, ofields) in oc {
                    match nc.get(cname) {
                        None => alarms.push(DiffAlarm {
                            kind: "wire_schema_breaking",
                            subject: name.clone(),
                            detail: format!("enum wire case `{cname}` was removed or renamed"),
                        }),
                        Some(nfields) => {
                            compare_field_maps(
                                &format!("{name}.{cname}"),
                                ofields,
                                nfields,
                                alarms,
                            );
                        }
                    }
                }
            }
            _ => alarms.push(DiffAlarm {
                kind: "wire_schema_breaking",
                subject: name.clone(),
                detail: "exposed wire type kind changed between struct and enum".to_string(),
            }),
        }
    }
}

fn attenuation_prefix(entry: &str) -> &str {
    entry.split('(').next().unwrap_or(entry)
}

fn parse_string_list_items(entry: &str) -> Option<BTreeSet<String>> {
    let start = entry.find('[')?;
    let end = entry.rfind(']')?;
    if end <= start {
        return None;
    }
    let mut set = BTreeSet::new();
    for part in entry[start + 1..end].split(',') {
        let trimmed = part.trim().trim_matches('"');
        if !trimmed.is_empty() {
            set.insert(trimmed.to_string());
        }
    }
    Some(set)
}

fn check_capability_alarms(
    added_caps: &[String],
    old_att: &[String],
    new_att: &[String],
    added_att: &[String],
    removed_att: &[String],
    dep_widened: &[CapabilityWidening],
    alarms: &mut Vec<DiffAlarm>,
) {
    for cap in added_caps {
        alarms.push(DiffAlarm {
            kind: "capability_widened",
            subject: cap.clone(),
            detail: format!("added root capability `{cap}`"),
        });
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
    for rem in removed_att {
        let prefix = attenuation_prefix(rem);
        let replacement = added_att.iter().find(|a| attenuation_prefix(a) == prefix);
        match replacement {
            None => {
                if !new_att.iter().any(|a| attenuation_prefix(a) == prefix) {
                    alarms.push(DiffAlarm {
                        kind: "capability_widened",
                        subject: prefix.to_string(),
                        detail: format!("attenuation removed: {rem}"),
                    });
                }
            }
            Some(add) => {
                let widened = match (parse_string_list_items(rem), parse_string_list_items(add)) {
                    (Some(oset), Some(nset)) => nset.iter().any(|x| !oset.contains(x)),
                    _ => true,
                };
                if widened {
                    alarms.push(DiffAlarm {
                        kind: "capability_widened",
                        subject: prefix.to_string(),
                        detail: format!("attenuation widened: {rem} -> {add}"),
                    });
                }
            }
        }
    }
    let _ = old_att;
}

fn check_public_api_alarms(
    old_pub: &[PubItem],
    new_pub: &[PubItem],
    old_matched: &[bool],
    changed_pub: &[(usize, usize)],
    contracts: &[ContractItem],
    alarms: &mut Vec<DiffAlarm>,
) {
    let mut flagged: BTreeSet<String> = BTreeSet::new();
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
        if matches!(
            c.outcome,
            ContractOutcome::SignatureChanged | ContractOutcome::Removed
        ) && !flagged.contains(&c.name)
        {
            alarms.push(DiffAlarm {
                kind: "public_api_breaking",
                subject: c.name.clone(),
                detail: format!("contract target {}: {}", c.outcome.as_str(), c.name),
            });
        }
    }
}

fn rehearse_migration(
    inp: &AlarmInputs<'_>,
    alarms: &mut Vec<DiffAlarm>,
) -> MigrationRehearsalResult {
    let old_s = inp.old_s;
    let old_p = inp.old_p;
    let new_s = inp.new_s;
    let new_p = inp.new_p;
    let data_dir = inp.data_dir;
    let migration = inp.migration;
    let library = inp.library;
    let Some(mig_name) = migration.filter(|m| !m.is_empty()) else {
        let msg =
            "durable actor state schema changed; provide --migrate Module.fn to verify migration"
                .to_string();
        alarms.push(DiffAlarm {
            kind: "migration_unverified",
            subject: "durable.state".to_string(),
            detail: msg.clone(),
        });
        return MigrationRehearsalResult {
            attempted: false,
            verified: false,
            source: "none",
            migration: None,
            message: msg,
        };
    };

    let mut bdiags = DiagBag::new();
    let Some((old_bundle, _)) =
        bundle_from_loaded_program(&old_p.modules, &old_s.sources, false, false, &mut bdiags)
    else {
        let msg = "could not bundle OLD program for migration rehearsal".to_string();
        alarms.push(DiffAlarm {
            kind: "migration_unverified",
            subject: mig_name.to_string(),
            detail: msg.clone(),
        });
        return MigrationRehearsalResult {
            attempted: true,
            verified: false,
            source: "none",
            migration: Some(mig_name.to_string()),
            message: msg,
        };
    };
    let Some((new_bundle, _)) =
        bundle_from_loaded_program(&new_p.modules, &new_s.sources, true, false, &mut bdiags)
    else {
        let msg = "could not bundle NEW program for migration rehearsal".to_string();
        alarms.push(DiffAlarm {
            kind: "migration_unverified",
            subject: mig_name.to_string(),
            detail: msg.clone(),
        });
        return MigrationRehearsalResult {
            attempted: true,
            verified: false,
            source: "none",
            migration: Some(mig_name.to_string()),
            message: msg,
        };
    };

    let mut report = UpgradeReport::default();
    let Some(old_img) = compile_image_sync_for(
        &old_bundle,
        None,
        None,
        None,
        library,
        None,
        [0u8; 32],
        0,
        &mut report,
    ) else {
        let msg = if report.message.is_empty() {
            "OLD program failed to compile for migration rehearsal".to_string()
        } else {
            report.message.clone()
        };
        alarms.push(DiffAlarm {
            kind: "migration_unverified",
            subject: mig_name.to_string(),
            detail: msg.clone(),
        });
        return MigrationRehearsalResult {
            attempted: true,
            verified: false,
            source: "none",
            migration: Some(mig_name.to_string()),
            message: msg,
        };
    };

    let (source_kind, old_state_bytes) = if let Some(dir) = data_dir {
        let db_path = match resolve_offline_actor_store(dir, None) {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("could not resolve store in --data {}: {e}", dir.display());
                alarms.push(DiffAlarm {
                    kind: "migration_unverified",
                    subject: mig_name.to_string(),
                    detail: msg.clone(),
                });
                return MigrationRehearsalResult {
                    attempted: true,
                    verified: false,
                    source: "data_dir",
                    migration: Some(mig_name.to_string()),
                    message: msg,
                };
            }
        };
        let store = match ServiceStore::open(Some(&db_path)) {
            Ok(s) => s,
            Err(e) => {
                let msg = format!("could not open store {}: {e:?}", db_path.display());
                alarms.push(DiffAlarm {
                    kind: "migration_unverified",
                    subject: mig_name.to_string(),
                    detail: msg.clone(),
                });
                return MigrationRehearsalResult {
                    attempted: true,
                    verified: false,
                    source: "data_dir",
                    migration: Some(mig_name.to_string()),
                    message: msg,
                };
            }
        };
        match store.read_head_snapshot() {
            Ok(Some((_, snap))) => ("data_dir", snap.bytes),
            Ok(None) => {
                let msg = format!("no saved snapshot found in --data {}", dir.display());
                alarms.push(DiffAlarm {
                    kind: "migration_unverified",
                    subject: mig_name.to_string(),
                    detail: msg.clone(),
                });
                return MigrationRehearsalResult {
                    attempted: true,
                    verified: false,
                    source: "data_dir",
                    migration: Some(mig_name.to_string()),
                    message: msg,
                };
            }
            Err(e) => {
                let msg = format!(
                    "could not read snapshot from --data {}: {e:?}",
                    dir.display()
                );
                alarms.push(DiffAlarm {
                    kind: "migration_unverified",
                    subject: mig_name.to_string(),
                    detail: msg.clone(),
                });
                return MigrationRehearsalResult {
                    attempted: true,
                    verified: false,
                    source: "data_dir",
                    migration: Some(mig_name.to_string()),
                    message: msg,
                };
            }
        }
    } else {
        let old_file = old_img.image.file();
        let old_svc = &old_file.services[old_img.service as usize];
        let mut proc = Process::new(
            &old_img.image,
            Limits::default(),
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let init_val = match proc.call(old_svc.start, Vec::new()) {
            Outcome::Returned(v) => v,
            Outcome::Failed(d) | Outcome::Stopped(d) => {
                let msg = format!("OLD actor initial state failed: {}", d.reason);
                alarms.push(DiffAlarm {
                    kind: "migration_unverified",
                    subject: mig_name.to_string(),
                    detail: msg.clone(),
                });
                return MigrationRehearsalResult {
                    attempted: true,
                    verified: false,
                    source: "synthetic_initial",
                    migration: Some(mig_name.to_string()),
                    message: msg,
                };
            }
        };
        let mut buf = Vec::new();
        if encode_value(&old_file.types, old_svc.state_type, &init_val, &mut buf).is_err() {
            let msg = "could not encode synthetic OLD initial state".to_string();
            alarms.push(DiffAlarm {
                kind: "migration_unverified",
                subject: mig_name.to_string(),
                detail: msg.clone(),
            });
            return MigrationRehearsalResult {
                attempted: true,
                verified: false,
                source: "synthetic_initial",
                migration: Some(mig_name.to_string()),
                message: msg,
            };
        }
        ("synthetic_initial", buf)
    };

    let Some(next_img) = compile_image_sync_for(
        &new_bundle,
        Some(&old_bundle),
        Some(mig_name),
        None,
        library,
        None,
        [0u8; 32],
        1,
        &mut report,
    ) else {
        let msg = if report.message.is_empty() {
            format!("migration `{mig_name}` failed to compile or check")
        } else {
            report.message.clone()
        };
        alarms.push(DiffAlarm {
            kind: "migration_unverified",
            subject: mig_name.to_string(),
            detail: msg.clone(),
        });
        return MigrationRehearsalResult {
            attempted: true,
            verified: false,
            source: source_kind,
            migration: Some(mig_name.to_string()),
            message: msg,
        };
    };

    let old_state_type_name = old_img
        .image
        .file()
        .types
        .get(old_img.image.file().services[old_img.service as usize].state_type)
        .name
        .as_deref();

    let migrated = run_migration_state(
        &next_img.image,
        next_img.service,
        Some(mig_name),
        old_state_type_name,
        &old_state_bytes,
        true,
        old_img.schema_synthesized || next_img.schema_synthesized,
        &mut report,
    );
    if migrated.is_some() && report.code == 0 {
        MigrationRehearsalResult {
            attempted: true,
            verified: true,
            source: source_kind,
            migration: Some(mig_name.to_string()),
            message: format!(
                "migration `{mig_name}` rehearsed cleanly against {source_kind} state"
            ),
        }
    } else {
        let msg = if report.message.is_empty() {
            format!("migration `{mig_name}` failed during rehearsal")
        } else {
            report.message.clone()
        };
        alarms.push(DiffAlarm {
            kind: "migration_unverified",
            subject: mig_name.to_string(),
            detail: msg.clone(),
        });
        MigrationRehearsalResult {
            attempted: true,
            verified: false,
            source: source_kind,
            migration: Some(mig_name.to_string()),
            message: msg,
        }
    }
}

pub(crate) struct AlarmInputs<'a> {
    pub old_s: &'a Side,
    pub old_p: &'a CheckedProgram,
    pub new_s: &'a Side,
    pub new_p: &'a CheckedProgram,
    pub added_caps: &'a [String],
    pub old_att: &'a [String],
    pub new_att: &'a [String],
    pub added_att: &'a [String],
    pub removed_att: &'a [String],
    pub dep_widened: &'a [CapabilityWidening],
    pub old_pub: &'a [PubItem],
    pub new_pub: &'a [PubItem],
    pub old_matched: &'a [bool],
    pub changed_pub: &'a [(usize, usize)],
    pub contracts: &'a [ContractItem],
    pub migration_required: bool,
    pub data_dir: Option<&'a Path>,
    pub migration: Option<&'a str>,
    pub library: Option<&'a Path>,
    pub library_mode: &'a LibraryMode,
}

pub(crate) fn evaluate_trust_receipt_alarms(
    inp: &AlarmInputs<'_>,
) -> (Vec<DiffAlarm>, Option<MigrationRehearsalResult>) {
    let mut alarms = Vec::new();
    check_spec_alarms(
        inp.old_s,
        inp.old_p,
        inp.new_s,
        inp.new_p,
        inp.library_mode,
        &mut alarms,
    );
    check_wire_schema_alarms(inp.old_p, inp.new_p, &mut alarms);
    check_capability_alarms(
        inp.added_caps,
        inp.old_att,
        inp.new_att,
        inp.added_att,
        inp.removed_att,
        inp.dep_widened,
        &mut alarms,
    );
    check_public_api_alarms(
        inp.old_pub,
        inp.new_pub,
        inp.old_matched,
        inp.changed_pub,
        inp.contracts,
        &mut alarms,
    );
    let rehearsal = if inp.migration_required {
        Some(rehearse_migration(inp, &mut alarms))
    } else {
        None
    };
    (alarms, rehearsal)
}
