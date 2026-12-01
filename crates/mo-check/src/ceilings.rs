//! Capability ceilings on dependencies: a `mo.toml` entry's `allow = [...]` names every
//! capability that package's code may use (reference 10.3).
//!
//! A capability is only ever used through a value of its type, so it is enough to refuse any
//! binding or expression of a capability type outside the list.

use std::collections::BTreeSet;

use mo_base::{DiagBag, Diagnostic, Span};
use mo_def::ErrorCode;

use crate::checked::{CheckedBody, CheckedProgram};
use crate::ids::{ModuleId, TypeId};
use crate::types::{SourceTypeKind, capability_allowed, is_capability_name};

fn capabilities_in(program: &CheckedProgram, ty: TypeId, out: &mut BTreeSet<String>) {
    let source = program.signatures.types.get(ty);
    if source.kind == SourceTypeKind::Named {
        let name = match source.module.map(|module| program.modules.module(module)) {
            Some(owner) if owner.library => format!("{}.{}", owner.name, source.name),
            _ => source.name.clone(),
        };
        if is_capability_name(&name) {
            out.insert(name);
        }
    }
    for &argument in &source.arguments {
        capabilities_in(program, argument, out);
    }
}

fn check_body(program: &CheckedProgram, module: ModuleId, body: &CheckedBody, diags: &mut DiagBag) {
    let owner = program.modules.module(module);
    let Some(allow) = &owner.allow else {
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
    let mut reported = BTreeSet::new();
    for (span, ty) in uses {
        let mut found = BTreeSet::new();
        capabilities_in(program, ty, &mut found);
        for capability in found {
            if capability_allowed(allow, &capability) || !reported.insert(capability.clone()) {
                continue;
            }
            report(diags, span, &capability, allow);
        }
    }
}

fn report(diags: &mut DiagBag, span: Span, capability: &str, allow: &[String]) {
    let listed: Vec<String> = allow.iter().map(|name| format!("\"{name}\"")).collect();
    let _ = diags.push(
        Diagnostic::new(
            ErrorCode::CapabilityCeiling,
            span,
            "a dependency uses a capability its mo.toml entry does not allow",
        )
        .with_primary_text(format!(
            "{capability} is not in allow = [{}]",
            listed.join(", ")
        )),
    );
}

/// Reports each first use of a capability, per function, constant or service, that the using module's
/// `allow` ceiling does not permit (`E1111`).
pub fn check_capability_ceilings(program: &CheckedProgram, diags: &mut DiagBag) {
    for function in &program.functions {
        check_body(program, function.symbol.module, &function.body, diags);
    }
    for constant in &program.constants {
        check_body(
            program,
            constant.symbol.module,
            &constant.initializer,
            diags,
        );
    }
    for service in &program.services {
        check_body(program, service.module, &service.initializer, diags);
        for timer in &service.timers {
            check_body(program, service.module, &timer.interval, diags);
        }
    }
}
