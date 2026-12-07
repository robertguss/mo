use std::collections::{BTreeMap, BTreeSet};

use mo_check::{CheckedProgram, ModuleId, SourceTypeKind, SymIdx, SymRef, TypeId};
use mo_syntax::SyntaxKind;

use super::DiffAlarm;

#[derive(Debug, Clone, PartialEq, Eq)]
struct WireField {
    wire_name: String,
    required: bool,
    inner_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WireCase {
    unnamed: bool,
    fields: BTreeMap<String, WireField>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WireTypeDef {
    Struct(BTreeMap<String, WireField>),
    Enum {
        all_unit: bool,
        cases: BTreeMap<String, WireCase>,
    },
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

fn wire_type_repr_norm(
    prog: &CheckedProgram,
    ty: TypeId,
    param_map: &mut BTreeMap<String, usize>,
) -> String {
    let t = prog.signatures.types.get(ty);
    match t.kind {
        SourceTypeKind::Parameter => {
            let next = param_map.len();
            let idx = *param_map.entry(t.name.clone()).or_insert(next);
            format!("T{idx}")
        }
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
                    s.push_str(&wire_type_repr_norm(prog, arg, param_map));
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
                s.push_str(&wire_type_repr_norm(prog, arg, param_map));
            }
            s.push(')');
            s
        }
        SourceTypeKind::Function => "fn".to_string(),
    }
}

fn lookup_type_symbol(prog: &CheckedProgram, mid: ModuleId, name: &str) -> Option<SymRef> {
    prog.interfaces
        .scope(mid)
        .symbols
        .iter()
        .enumerate()
        .find(|(_, s)| {
            s.name == name && matches!(s.decl_kind, SyntaxKind::Struct | SyntaxKind::Enum)
        })
        .map(|(i, _)| SymRef::new(mid, SymIdx(i as u32)))
}

fn type_is_json_capable(
    prog: &CheckedProgram,
    ty: TypeId,
    visiting: &mut BTreeSet<SymRef>,
) -> bool {
    let t = prog.signatures.types.get(ty);
    match t.kind {
        SourceTypeKind::Function => false,
        SourceTypeKind::Parameter => true,
        SourceTypeKind::Tuple => t
            .arguments
            .iter()
            .all(|&a| type_is_json_capable(prog, a, visiting)),
        SourceTypeKind::Named => {
            if t.module.is_none() {
                if mo_check::is_capability_name(&t.name) {
                    return false;
                }
                return t
                    .arguments
                    .iter()
                    .all(|&a| type_is_json_capable(prog, a, visiting));
            }
            let Some(mid) = t.module else {
                return false;
            };
            if !t
                .arguments
                .iter()
                .all(|&a| type_is_json_capable(prog, a, visiting))
            {
                return false;
            }
            if prog.modules.module(mid).library {
                return true;
            }
            let Some(sym_ref) = lookup_type_symbol(prog, mid, &t.name) else {
                return false;
            };
            symbol_is_json_capable(prog, sym_ref, visiting)
        }
    }
}

fn symbol_is_json_capable(
    prog: &CheckedProgram,
    sym_ref: SymRef,
    visiting: &mut BTreeSet<SymRef>,
) -> bool {
    if !visiting.insert(sym_ref) {
        return true;
    }
    let sym = prog.interfaces.symbol(sym_ref);
    let ok = match sym.decl_kind {
        SyntaxKind::Struct => prog
            .signatures
            .data_signature_by_symbol(sym_ref)
            .is_some_and(|(_, ds)| {
                ds.fields
                    .iter()
                    .all(|f| type_is_json_capable(prog, f.ty, visiting))
            }),
        SyntaxKind::Enum => {
            let mut all_ok = true;
            for ds in &prog.signatures.data {
                let ds_sym = prog.interfaces.symbol(ds.symbol);
                if ds.symbol.module == sym_ref.module
                    && ds_sym.owner == Some(sym_ref.symbol)
                    && !ds
                        .fields
                        .iter()
                        .all(|f| type_is_json_capable(prog, f.ty, visiting))
                {
                    all_ok = false;
                    break;
                }
            }
            all_ok
        }
        _ => false,
    };
    visiting.remove(&sym_ref);
    ok
}

fn collect_referenced_types(prog: &CheckedProgram, ty: TypeId, queue: &mut Vec<SymRef>) {
    let t = prog.signatures.types.get(ty);
    for &arg in &t.arguments {
        collect_referenced_types(prog, arg, queue);
    }
    if t.kind == SourceTypeKind::Named
        && let Some(mid) = t.module
        && !prog.modules.module(mid).library
        && let Some(sym_ref) = lookup_type_symbol(prog, mid, &t.name)
    {
        queue.push(sym_ref);
    }
}

fn collect_fields_map(
    prog: &CheckedProgram,
    ds: &mo_check::DataSignature,
    param_map: &mut BTreeMap<String, usize>,
    queue: &mut Vec<SymRef>,
) -> BTreeMap<String, WireField> {
    let mut map = BTreeMap::new();
    for (pos, &fidx) in ds.by_index.iter().enumerate() {
        let fl = &ds.fields[fidx];
        collect_referenced_types(prog, fl.ty, queue);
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
                inner_type: wire_type_repr_norm(prog, inner_ty, param_map),
            },
        );
    }
    map
}

fn collect_exposed_wire_schemas(prog: &CheckedProgram) -> BTreeMap<String, WireTypeDef> {
    let mut out = BTreeMap::new();
    let mut queue: Vec<SymRef> = Vec::new();
    let mut visited: BTreeSet<SymRef> = BTreeSet::new();

    for (midx, m) in prog.modules.modules.iter().enumerate() {
        if m.library
            || m.is_black_box_test
            || m.name == "UpgradeOld"
            || m.name.starts_with("UpgradeOld.")
        {
            continue;
        }
        let mid = ModuleId(midx as u32);
        let scope = prog.interfaces.scope(mid);
        for (sidx, sym) in scope.symbols.iter().enumerate() {
            if !sym.exported
                || !sym.insides
                || !matches!(sym.decl_kind, SyntaxKind::Struct | SyntaxKind::Enum)
            {
                continue;
            }
            let sym_ref = SymRef::new(mid, SymIdx(sidx as u32));
            let mut visiting = BTreeSet::new();
            if symbol_is_json_capable(prog, sym_ref, &mut visiting) {
                queue.push(sym_ref);
            }
        }
    }

    while let Some(sym_ref) = queue.pop() {
        if !visited.insert(sym_ref) {
            continue;
        }
        let m = prog.modules.module(sym_ref.module);
        if m.library
            || m.is_black_box_test
            || m.name == "UpgradeOld"
            || m.name.starts_with("UpgradeOld.")
        {
            continue;
        }
        let sym = prog.interfaces.symbol(sym_ref);
        if !matches!(sym.decl_kind, SyntaxKind::Struct | SyntaxKind::Enum) {
            continue;
        }
        let name = format!("{}.{}", m.name, sym.name);
        let mut param_map = BTreeMap::new();
        if sym.decl_kind == SyntaxKind::Struct {
            if let Some((_, ds)) = prog.signatures.data_signature_by_symbol(sym_ref) {
                let fields = collect_fields_map(prog, ds, &mut param_map, &mut queue);
                out.insert(name, WireTypeDef::Struct(fields));
            }
        } else {
            let mut cases = BTreeMap::new();
            let mut all_unit = true;
            for ds in &prog.signatures.data {
                let ds_sym = prog.interfaces.symbol(ds.symbol);
                if ds.symbol.module == sym_ref.module && ds_sym.owner == Some(sym_ref.symbol) {
                    let wire = ds.effective_case_wire(&ds_sym.name).to_string();
                    let unnamed = ds.unnamed;
                    if !ds.fields.is_empty() {
                        all_unit = false;
                    }
                    let fields = collect_fields_map(prog, ds, &mut param_map, &mut queue);
                    cases.insert(wire, WireCase { unnamed, fields });
                }
            }
            out.insert(name, WireTypeDef::Enum { all_unit, cases });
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
                } else if of.required && !nf.required {
                    alarms.push(DiffAlarm {
                        kind: "wire_schema_breaking",
                        subject: subject.to_string(),
                        detail: format!(
                            "wire field `{wname}` changed from required to optional/nullable"
                        ),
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

pub(super) fn check_wire_schema_alarms(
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
            (
                WireTypeDef::Enum {
                    all_unit: o_unit,
                    cases: oc,
                },
                WireTypeDef::Enum {
                    all_unit: n_unit,
                    cases: nc,
                },
            ) => {
                if o_unit != n_unit {
                    alarms.push(DiffAlarm {
                        kind: "wire_schema_breaking",
                        subject: name.clone(),
                        detail: "enum JSON wire representation changed between string-only and tagged-payload"
                            .to_string(),
                    });
                }
                for (cname, ocase) in oc {
                    match nc.get(cname) {
                        None => alarms.push(DiffAlarm {
                            kind: "wire_schema_breaking",
                            subject: name.clone(),
                            detail: format!("enum wire case `{cname}` was removed or renamed"),
                        }),
                        Some(ncase) => {
                            if !ocase.fields.is_empty()
                                && !ncase.fields.is_empty()
                                && ocase.unnamed != ncase.unnamed
                            {
                                alarms.push(DiffAlarm {
                                    kind: "wire_schema_breaking",
                                    subject: format!("{name}.{cname}"),
                                    detail: "enum case payload encoding changed between positional and named"
                                        .to_string(),
                                });
                            }
                            compare_field_maps(
                                &format!("{name}.{cname}"),
                                &ocase.fields,
                                &ncase.fields,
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
