use std::collections::{BTreeMap, BTreeSet, HashMap};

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

fn check_uses(
    program: &CheckedProgram,
    fields: &Fields,
    module: ModuleId,
    uses: impl IntoIterator<Item = (Span, TypeId)>,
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

fn check_body_with_extra(
    program: &CheckedProgram,
    fields: &Fields,
    module: ModuleId,
    body: &CheckedBody,
    extra: Option<(Span, TypeId)>,
    diags: &mut DiagBag,
) {
    let owner = program.modules.module(module);
    let tree = &owner.syntax.tree;
    let uses = body
        .bindings
        .iter()
        .map(|binding| (binding.span, binding.ty))
        .chain(
            body.items
                .iter()
                .map(|expression| (tree.node(expression.syntax).span, expression.ty)),
        )
        .chain(extra);
    check_uses(program, fields, module, uses, diags);
    for expression in &body.items {
        if let Some(sym) = expression.symbol
            && !expression.arguments.is_empty()
            && sym.module != module
        {
            let span = tree.node(expression.syntax).span;
            check_uses(
                program,
                fields,
                sym.module,
                expression.arguments.iter().map(|arg| (span, arg.ty)),
                diags,
            );
        }
    }
}

fn check_body(
    program: &CheckedProgram,
    fields: &Fields,
    module: ModuleId,
    body: &CheckedBody,
    diags: &mut DiagBag,
) {
    check_body_with_extra(program, fields, module, body, None, diags);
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

pub(crate) fn check_messages(program: &CheckedProgram, diags: &mut DiagBag) {
    let mut checked = BTreeSet::new();
    let mut cache = HashMap::new();
    let mut check = |ty, span| {
        if checked.insert(ty)
            && program
                .signatures
                .transfer_cached(ty, &mut cache)
                .invalid_payload
        {
            let diagnostic = Diagnostic::new(
                ErrorCode::CapabilityCapture,
                span,
                "a process message contains a capability, single-owner handle, actor or function",
            )
            .with_primary_text("unsafe message type")
            .with_reason(
                "Messages may contain only data, Pid, MonitorRef and ProcessId (reference 11.4).",
            );
            let _ = diags.push(diagnostic);
        }
    };
    for data in &program.signatures.data {
        for field in &data.fields {
            check(field.ty, field.annotation_span);
        }
    }
    for function in &program.signatures.functions {
        if let Some(ty) = function.ty {
            check(ty, program.interfaces.symbol(function.function).name_span);
        }
    }
    let mut check_body = |module, body: &CheckedBody| {
        let tree = &program.modules.module(module).syntax.tree;
        for binding in &body.bindings {
            check(binding.ty, binding.span);
        }
        for item in &body.items {
            check(item.ty, tree.node(item.syntax).span);
        }
    };
    visit_bodies(program, &mut check_body);
    for service in &program.services {
        for promise in &service.promises {
            check_body(service.module, &promise.spec.body);
            for anchor in &promise.anchors {
                check_body(service.module, &anchor.body);
            }
        }
    }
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
    for data in &program.signatures.data {
        check_uses(
            program,
            fields,
            data.symbol.module,
            data.fields.iter().map(|f| (f.annotation_span, f.ty)),
            diags,
        );
    }
    let fn_sigs: HashMap<SymRef, (Span, TypeId)> = program
        .signatures
        .functions
        .iter()
        .filter_map(|function| {
            function.ty.map(|ty| {
                (
                    function.function,
                    (program.interfaces.symbol(function.function).name_span, ty),
                )
            })
        })
        .collect();
    let mut checked_fns = BTreeSet::new();
    for spec in &program.specs {
        check_body(program, fields, spec.module, &spec.body, diags);
    }
    for function in &program.functions {
        checked_fns.insert(function.symbol);
        check_body_with_extra(
            program,
            fields,
            function.symbol.module,
            &function.body,
            fn_sigs.get(&function.symbol).copied(),
            diags,
        );
    }
    for (&sym, &(span, ty)) in &fn_sigs {
        if !checked_fns.contains(&sym) {
            check_uses(
                program,
                fields,
                sym.module,
                std::iter::once((span, ty)),
                diags,
            );
        }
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
        for promise in &service.promises {
            check_body(program, fields, service.module, &promise.spec.body, diags);
            for anchor in &promise.anchors {
                check_body(program, fields, service.module, &anchor.body, diags);
            }
        }
    }
}

fn visit_bodies(program: &CheckedProgram, mut visit: impl FnMut(ModuleId, &CheckedBody)) {
    for spec in &program.specs {
        visit(spec.module, &spec.body);
    }
    for function in &program.functions {
        visit(function.symbol.module, &function.body);
    }
    for constant in &program.constants {
        visit(constant.symbol.module, &constant.initializer);
    }
    for service in &program.services {
        visit(service.module, &service.initializer);
        for timer in &service.timers {
            visit(service.module, &timer.interval);
        }
    }
}
