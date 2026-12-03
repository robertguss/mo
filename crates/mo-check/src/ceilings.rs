use std::collections::{BTreeMap, BTreeSet};

use mo_base::{DiagBag, Diagnostic, Span};
use mo_def::ErrorCode;

use crate::checked::{CheckedBody, CheckedProgram};
use crate::ids::{ModuleId, SymRef, TypeId};
use crate::types::{SourceTypeKind, capability_allowed, is_capability_name};

type Fields = BTreeMap<SymRef, Vec<TypeId>>;

fn capabilities_in(
    program: &CheckedProgram,
    fields: &Fields,
    ty: TypeId,
    inside: bool,
    seen: &mut BTreeSet<SymRef>,
    out: &mut BTreeSet<(String, bool)>,
) {
    let source = program.signatures.types.get(ty);
    if source.kind == SourceTypeKind::Named {
        let name = match source.module.map(|module| program.modules.module(module)) {
            Some(owner) if owner.library => format!("{}.{}", owner.name, source.name),
            _ => source.name.clone(),
        };
        if is_capability_name(&name) {
            out.insert((name, inside));
        }
        if let Some(owner) = source.owner.as_source()
            && seen.insert(owner)
        {
            for &field in fields.get(&owner).map_or(&[][..], Vec::as_slice) {
                capabilities_in(program, fields, field, true, seen, out);
            }
        }
    }
    for &argument in &source.arguments {
        capabilities_in(program, fields, argument, inside, seen, out);
    }
}

fn check_body(
    program: &CheckedProgram,
    fields: &Fields,
    module: ModuleId,
    body: &CheckedBody,
    diags: &mut DiagBag,
) {
    let owner = program.modules.module(module);
    let Some(allow) = owner
        .package
        .and_then(|pkg| program.modules.packages.get(pkg))
        .and_then(|pkg| pkg.allow.as_ref())
    else {
        return;
    };
    let tree = &owner.syntax.tree;
    let uses = body
        .bindings
        .iter()
        .map(|binding| (binding.span, binding.ty))
        .chain(
            body.items
                .iter()
                .map(|expression| (tree.node(expression.syntax).span, expression.ty)),
        );
    let mut clean = BTreeSet::new();
    let mut reported = BTreeSet::new();
    for (span, ty) in uses {
        if clean.contains(&ty) {
            continue;
        }
        let mut found = BTreeSet::new();
        capabilities_in(program, fields, ty, false, &mut BTreeSet::new(), &mut found);
        found.retain(|(capability, _)| !capability_allowed(allow, capability));
        if found.is_empty() {
            clean.insert(ty);
        }
        for (capability, inside) in found {
            if reported.insert(capability.clone()) {
                report(diags, span, &capability, inside, allow);
            }
        }
    }
}

fn report(diags: &mut DiagBag, span: Span, capability: &str, inside: bool, allow: &[String]) {
    let listed: Vec<String> = allow.iter().map(|name| format!("\"{name}\"")).collect();
    let listed = listed.join(", ");
    let _ = diags.push(
        Diagnostic::new(
            ErrorCode::CapabilityCeiling,
            span,
            "a dependency uses a capability its mo.toml entry does not allow",
        )
        .with_primary_text(match inside {
            false => format!("{capability} is not in allow = [{listed}]"),
            true => format!("this holds a {capability}, which is not in allow = [{listed}]"),
        }),
    );
}

pub fn check_capability_ceilings(program: &CheckedProgram, diags: &mut DiagBag) {
    let mut fields = Fields::new();
    for data in &program.signatures.data {
        if let Some(owner) = program.signatures.types.get(data.ty).owner.as_source() {
            fields
                .entry(owner)
                .or_default()
                .extend(data.fields.iter().map(|field| field.ty));
        }
    }
    let fields = &fields;
    for function in &program.functions {
        check_body(
            program,
            fields,
            function.symbol.module,
            &function.body,
            diags,
        );
    }
    for constant in &program.constants {
        check_body(
            program,
            fields,
            constant.symbol.module,
            &constant.initializer,
            diags,
        );
    }
    for service in &program.services {
        check_body(program, fields, service.module, &service.initializer, diags);
        for timer in &service.timers {
            check_body(program, fields, service.module, &timer.interval, diags);
        }
    }
}
