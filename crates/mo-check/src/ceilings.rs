use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use mo_base::{DiagBag, Diagnostic, Span};
use mo_def::ErrorCode;
use mo_def::limits::MO_LIMIT_PROGRAM_CHECK_WORK;

use crate::abilities::TypeArgument;
use crate::checked::{CheckedAbilityUse, CheckedBody, CheckedProgram, CheckedSpec, ConstructorRef};
use crate::ids::{ModuleId, ProofId, SymRef, TypeId};
use crate::types::{SourceTypeKind, capability_allowed, is_capability_name};

type Fields = BTreeMap<SymRef, Vec<TypeId>>;
type NominalParams = HashMap<SymRef, Vec<TypeId>>;
type ParamModules = HashMap<TypeId, BTreeSet<ModuleId>>;

fn is_mutating_file_op(name: &str) -> bool {
    matches!(
        name,
        "Files.write_at" | "Files.truncate" | "Files.sync" | "Files.lock_exclusive"
    )
}

fn module_allow(program: &CheckedProgram, module: ModuleId) -> Option<&[String]> {
    program
        .modules
        .module(module)
        .package
        .and_then(|pkg| program.modules.packages.get(pkg))
        .and_then(|pkg| pkg.allow.as_deref())
}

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

fn collect_params_in(
    program: &CheckedProgram,
    fields: &Fields,
    ty: TypeId,
    seen_types: &mut BTreeSet<TypeId>,
    seen_owners: &mut BTreeSet<SymRef>,
    out: &mut Vec<TypeId>,
) {
    if !seen_types.insert(ty) {
        return;
    }
    let source = program.signatures.types.get(ty);
    if source.kind == SourceTypeKind::Parameter {
        out.push(ty);
        return;
    }
    if source.kind == SourceTypeKind::Named
        && let Some(owner) = source.owner.as_source()
        && seen_owners.insert(owner)
    {
        for &field in fields.get(&owner).map_or(&[][..], Vec::as_slice) {
            collect_params_in(program, fields, field, seen_types, seen_owners, out);
        }
    }
    for &argument in &source.arguments {
        collect_params_in(program, fields, argument, seen_types, seen_owners, out);
    }
}

struct ParamGraph {
    reverse_edges: HashMap<TypeId, Vec<TypeId>>,
    modules: ParamModules,
}

impl ParamGraph {
    fn new() -> Self {
        Self {
            reverse_edges: HashMap::new(),
            modules: HashMap::new(),
        }
    }

    fn seed_param(&mut self, program: &CheckedProgram, param: TypeId, module: ModuleId) {
        if module_allow(program, module).is_some() {
            self.modules.entry(param).or_default().insert(module);
        }
    }

    fn record_param_flow(
        &mut self,
        program: &CheckedProgram,
        fields: &Fields,
        arg_ty: TypeId,
        target_param: TypeId,
        target_module: ModuleId,
    ) {
        self.seed_param(program, target_param, target_module);
        let mut params = Vec::new();
        collect_params_in(
            program,
            fields,
            arg_ty,
            &mut BTreeSet::new(),
            &mut BTreeSet::new(),
            &mut params,
        );
        for src in params {
            if src != target_param {
                self.reverse_edges
                    .entry(target_param)
                    .or_default()
                    .push(src);
            }
            if module_allow(program, target_module).is_some() {
                self.modules.entry(src).or_default().insert(target_module);
            }
        }
    }

    fn record_type_args(
        &mut self,
        program: &CheckedProgram,
        fields: &Fields,
        args: &[TypeArgument],
        target_module: ModuleId,
    ) {
        for arg in args {
            let param_mod = program
                .signatures
                .types
                .get(arg.parameter)
                .module
                .unwrap_or(target_module);
            self.record_param_flow(program, fields, arg.ty, arg.parameter, param_mod);
            if param_mod != target_module {
                self.record_param_flow(program, fields, arg.ty, arg.parameter, target_module);
            }
        }
    }

    fn record_named_in_type(
        &mut self,
        program: &CheckedProgram,
        fields: &Fields,
        nominal_params: &NominalParams,
        ty: TypeId,
        seen: &mut BTreeSet<TypeId>,
    ) {
        if !seen.insert(ty) {
            return;
        }
        let source = program.signatures.types.get(ty);
        if source.kind == SourceTypeKind::Named
            && !source.arguments.is_empty()
            && let Some(owner) = source.owner.as_source()
        {
            let declared = nominal_params.get(&owner).map_or(&[][..], Vec::as_slice);
            for (idx, &arg_ty) in source.arguments.iter().enumerate() {
                if let Some(&param_ty) = declared.get(idx) {
                    self.record_param_flow(program, fields, arg_ty, param_ty, owner.module);
                } else if module_allow(program, owner.module).is_some() {
                    let mut params = Vec::new();
                    collect_params_in(
                        program,
                        fields,
                        arg_ty,
                        &mut BTreeSet::new(),
                        &mut BTreeSet::new(),
                        &mut params,
                    );
                    for src in params {
                        self.modules.entry(src).or_default().insert(owner.module);
                    }
                }
            }
        }
        for &arg in &source.arguments {
            self.record_named_in_type(program, fields, nominal_params, arg, seen);
        }
    }

    fn record_proof(
        &mut self,
        program: &CheckedProgram,
        fields: &Fields,
        nominal_params: &NominalParams,
        proof_id: ProofId,
        seen_proofs: &mut BTreeSet<ProofId>,
        seen_types: &mut BTreeSet<TypeId>,
    ) {
        if !seen_proofs.insert(proof_id) {
            return;
        }
        let proof = program.abilities.get(proof_id);
        self.record_named_in_type(program, fields, nominal_params, proof.ty, seen_types);
        if let Some(sym) = proof.function {
            self.record_type_args(program, fields, &proof.arguments, sym.module);
        }
        if let Some(sym) = proof.encode_function {
            self.record_type_args(program, fields, &proof.encode_arguments, sym.module);
        }
        if let Some(sym) = proof.decode_function {
            self.record_type_args(program, fields, &proof.decode_arguments, sym.module);
        }
        for method in &proof.user_methods {
            self.record_type_args(program, fields, &method.arguments, method.function.module);
            for &part in &method.parts {
                self.record_proof(
                    program,
                    fields,
                    nominal_params,
                    part,
                    seen_proofs,
                    seen_types,
                );
            }
        }
        for &part in proof
            .parts
            .iter()
            .chain(&proof.encode_parts)
            .chain(&proof.decode_parts)
        {
            self.record_proof(
                program,
                fields,
                nominal_params,
                part,
                seen_proofs,
                seen_types,
            );
        }
    }

    fn record_body(
        &mut self,
        program: &CheckedProgram,
        fields: &Fields,
        nominal_params: &NominalParams,
        body: &CheckedBody,
        seen_proofs: &mut BTreeSet<ProofId>,
        seen_types: &mut BTreeSet<TypeId>,
    ) {
        for binding in &body.bindings {
            self.record_named_in_type(program, fields, nominal_params, binding.ty, seen_types);
        }
        for expr in &body.items {
            self.record_named_in_type(program, fields, nominal_params, expr.ty, seen_types);
            if let Some(sym) = expr.symbol
                && !expr.arguments.is_empty()
            {
                self.record_type_args(program, fields, &expr.arguments, sym.module);
            }
            for ab in &expr.abilities {
                self.record_proof(
                    program,
                    fields,
                    nominal_params,
                    ab.implementation,
                    seen_proofs,
                    seen_types,
                );
            }
            if let Some(try_info) = &expr.try_info {
                self.record_named_in_type(
                    program,
                    fields,
                    nominal_params,
                    try_info.result,
                    seen_types,
                );
                if let Some(ConstructorRef::Source(sym)) = try_info.failure.or(try_info.wrapper) {
                    self.record_type_args(program, fields, &try_info.arguments, sym.module);
                }
                for ab in &try_info.abilities {
                    self.record_proof(
                        program,
                        fields,
                        nominal_params,
                        ab.implementation,
                        seen_proofs,
                        seen_types,
                    );
                }
            }
        }
        for pattern in &body.patterns {
            self.record_named_in_type(program, fields, nominal_params, pattern.ty, seen_types);
            if let Some(ConstructorRef::Source(sym)) = pattern.constructor
                && !pattern.arguments.is_empty()
            {
                self.record_type_args(program, fields, &pattern.arguments, sym.module);
            }
            for ab in &pattern.abilities {
                self.record_proof(
                    program,
                    fields,
                    nominal_params,
                    ab.implementation,
                    seen_proofs,
                    seen_types,
                );
            }
        }
        for lam in &body.lambdas {
            if let Some(sc) = &lam.scoped_call
                && let Some(callee) = sc.callee_symbol
                && module_allow(program, callee.module).is_some()
            {
                for &binding_id in &lam.captures {
                    let mut params = Vec::new();
                    collect_params_in(
                        program,
                        fields,
                        body.binding(binding_id).ty,
                        &mut BTreeSet::new(),
                        &mut BTreeSet::new(),
                        &mut params,
                    );
                    for src in params {
                        self.modules.entry(src).or_default().insert(callee.module);
                    }
                }
            }
        }
    }

    fn record_spec(
        &mut self,
        program: &CheckedProgram,
        fields: &Fields,
        nominal_params: &NominalParams,
        spec: &CheckedSpec,
        seen_proofs: &mut BTreeSet<ProofId>,
        seen_types: &mut BTreeSet<TypeId>,
    ) {
        let target_mod = spec.subject.map_or(spec.module, |id| {
            program.functions[id.index()].symbol.module
        });
        self.record_type_args(program, fields, &spec.arguments, target_mod);
        for ab in &spec.abilities {
            self.record_proof(
                program,
                fields,
                nominal_params,
                ab.implementation,
                seen_proofs,
                seen_types,
            );
        }
        self.record_body(
            program,
            fields,
            nominal_params,
            &spec.body,
            seen_proofs,
            seen_types,
        );
    }

    fn finish(mut self) -> ParamModules {
        let mut queue: VecDeque<TypeId> = self.modules.keys().copied().collect();
        let mut in_queue: BTreeSet<TypeId> = queue.iter().copied().collect();
        let mut budget = MO_LIMIT_PROGRAM_CHECK_WORK as usize;
        while let Some(dst) = queue.pop_front() {
            in_queue.remove(&dst);
            let Some(dst_mods) = self.modules.get(&dst).cloned() else {
                continue;
            };
            let Some(preds) = self.reverse_edges.get(&dst) else {
                continue;
            };
            for &src in preds {
                if budget == 0 {
                    return self.modules;
                }
                budget -= 1;
                let entry = self.modules.entry(src).or_default();
                let before = entry.len();
                entry.extend(dst_mods.iter().copied());
                if entry.len() != before && in_queue.insert(src) {
                    queue.push_back(src);
                }
            }
        }
        self.modules
    }
}

fn build_param_modules(
    program: &CheckedProgram,
    fields: &Fields,
    nominal_params: &NominalParams,
) -> ParamModules {
    let mut graph = ParamGraph::new();
    let mut seen_proofs = BTreeSet::new();
    let mut seen_types = BTreeSet::new();

    for nom in &program.signatures.nominals {
        for &arg in &program.signatures.types.get(nom.ty).arguments {
            graph.seed_param(program, arg, nom.symbol.module);
        }
    }
    for func in &program.signatures.functions {
        for &param in &func.type_parameters {
            graph.seed_param(program, param, func.function.module);
        }
        if let Some(ty) = func.ty {
            graph.record_named_in_type(program, fields, nominal_params, ty, &mut seen_types);
        }
    }
    for data in &program.signatures.data {
        for field in &data.fields {
            graph.record_named_in_type(program, fields, nominal_params, field.ty, &mut seen_types);
        }
    }
    for spec in &program.specs {
        graph.record_spec(
            program,
            fields,
            nominal_params,
            spec,
            &mut seen_proofs,
            &mut seen_types,
        );
    }
    for func in &program.functions {
        graph.record_body(
            program,
            fields,
            nominal_params,
            &func.body,
            &mut seen_proofs,
            &mut seen_types,
        );
    }
    for constant in &program.constants {
        graph.record_named_in_type(
            program,
            fields,
            nominal_params,
            constant.ty,
            &mut seen_types,
        );
        graph.record_body(
            program,
            fields,
            nominal_params,
            &constant.initializer,
            &mut seen_proofs,
            &mut seen_types,
        );
    }
    for service in &program.services {
        graph.record_named_in_type(
            program,
            fields,
            nominal_params,
            service.state,
            &mut seen_types,
        );
        graph.record_body(
            program,
            fields,
            nominal_params,
            &service.initializer,
            &mut seen_proofs,
            &mut seen_types,
        );
        for timer in &service.timers {
            graph.record_body(
                program,
                fields,
                nominal_params,
                &timer.interval,
                &mut seen_proofs,
                &mut seen_types,
            );
        }
        for promise in &service.promises {
            graph.record_spec(
                program,
                fields,
                nominal_params,
                &promise.spec,
                &mut seen_proofs,
                &mut seen_types,
            );
            for anchor in &promise.anchors {
                graph.record_spec(
                    program,
                    fields,
                    nominal_params,
                    anchor,
                    &mut seen_proofs,
                    &mut seen_types,
                );
            }
        }
    }
    graph.finish()
}

struct CeilingContext<'a> {
    program: &'a CheckedProgram,
    fields: &'a Fields,
    nominal_params: &'a NominalParams,
    param_modules: &'a ParamModules,
    reported_sites: HashSet<(ModuleId, Span, String)>,
}

impl<'a> CeilingContext<'a> {
    fn check_single_use(&mut self, module: ModuleId, span: Span, ty: TypeId, diags: &mut DiagBag) {
        let Some(allow) = module_allow(self.program, module) else {
            return;
        };
        let mut found = BTreeSet::new();
        capabilities_in(
            self.program,
            self.fields,
            ty,
            false,
            &mut BTreeSet::new(),
            &mut found,
        );
        found.retain(|(capability, _)| !capability_allowed(allow, capability));
        for (capability, inside) in found {
            if self
                .reported_sites
                .insert((module, span, capability.clone()))
            {
                report(diags, span, &capability, inside, allow);
            }
        }
    }

    fn check_type_arguments(
        &mut self,
        target_module: ModuleId,
        span: Span,
        arguments: &[TypeArgument],
        diags: &mut DiagBag,
    ) {
        for arg in arguments {
            self.check_single_use(target_module, span, arg.ty, diags);
            if let Some(mods) = self.param_modules.get(&arg.parameter) {
                for &m in mods {
                    if m != target_module {
                        self.check_single_use(m, span, arg.ty, diags);
                    }
                }
            }
            self.check_nominal_type(span, arg.ty, &mut BTreeSet::new(), diags);
        }
    }

    fn check_nominal_type(
        &mut self,
        span: Span,
        ty: TypeId,
        seen: &mut BTreeSet<TypeId>,
        diags: &mut DiagBag,
    ) {
        if !seen.insert(ty) {
            return;
        }
        let source = self.program.signatures.types.get(ty);
        if source.kind == SourceTypeKind::Named
            && !source.arguments.is_empty()
            && let Some(owner) = source.owner.as_source()
        {
            let declared = self
                .nominal_params
                .get(&owner)
                .map_or(&[][..], Vec::as_slice);
            for (idx, &arg_ty) in source.arguments.iter().enumerate() {
                self.check_single_use(owner.module, span, arg_ty, diags);
                if let Some(&param_ty) = declared.get(idx)
                    && let Some(mods) = self.param_modules.get(&param_ty)
                {
                    for &m in mods {
                        if m != owner.module {
                            self.check_single_use(m, span, arg_ty, diags);
                        }
                    }
                }
            }
        }
        for &arg in &source.arguments {
            self.check_nominal_type(span, arg, seen, diags);
        }
    }

    fn check_abilities(
        &mut self,
        span: Span,
        abilities: &[CheckedAbilityUse],
        diags: &mut DiagBag,
    ) {
        let mut seen = BTreeSet::new();
        for ab in abilities {
            self.check_proof(span, ab.implementation, &mut seen, diags);
        }
    }

    fn check_proof(
        &mut self,
        span: Span,
        proof_id: ProofId,
        seen: &mut BTreeSet<ProofId>,
        diags: &mut DiagBag,
    ) {
        if !seen.insert(proof_id) {
            return;
        }
        let proof = self.program.abilities.get(proof_id);
        self.check_nominal_type(span, proof.ty, &mut BTreeSet::new(), diags);
        if let Some(sym) = proof.function {
            self.check_type_arguments(sym.module, span, &proof.arguments, diags);
        }
        if let Some(sym) = proof.encode_function {
            self.check_type_arguments(sym.module, span, &proof.encode_arguments, diags);
        }
        if let Some(sym) = proof.decode_function {
            self.check_type_arguments(sym.module, span, &proof.decode_arguments, diags);
        }
        for method in &proof.user_methods {
            self.check_type_arguments(method.function.module, span, &method.arguments, diags);
            for &part in &method.parts {
                self.check_proof(span, part, seen, diags);
            }
        }
        for &part in proof
            .parts
            .iter()
            .chain(&proof.encode_parts)
            .chain(&proof.decode_parts)
        {
            self.check_proof(span, part, seen, diags);
        }
    }

    fn check_body_with_extra(
        &mut self,
        module: ModuleId,
        body: &CheckedBody,
        extra: Option<(Span, TypeId)>,
        diags: &mut DiagBag,
    ) {
        let tree = &self.program.modules.module(module).syntax.tree;
        let uses = body
            .bindings
            .iter()
            .map(|binding| (binding.span, binding.ty))
            .chain(
                body.items
                    .iter()
                    .map(|expression| (tree.node(expression.syntax).span, expression.ty)),
            )
            .chain(
                body.patterns
                    .iter()
                    .map(|pattern| (tree.node(pattern.syntax).span, pattern.ty)),
            )
            .chain(extra);
        check_uses(self.program, self.fields, module, uses, diags);

        if let Some((span, ty)) = extra {
            self.check_nominal_type(span, ty, &mut BTreeSet::new(), diags);
        }
        for binding in &body.bindings {
            self.check_nominal_type(binding.span, binding.ty, &mut BTreeSet::new(), diags);
        }
        let own_allow = module_allow(self.program, module);
        for expression in &body.items {
            let span = tree.node(expression.syntax).span;
            self.check_nominal_type(span, expression.ty, &mut BTreeSet::new(), diags);
            if let Some(allow) = own_allow
                && expression
                    .native
                    .as_deref()
                    .is_some_and(is_mutating_file_op)
                && !capability_allowed(allow, "Files")
                && self
                    .reported_sites
                    .insert((module, span, String::from("Files")))
            {
                report(diags, span, "Files", false, allow);
            }
            if let Some(sym) = expression.symbol
                && !expression.arguments.is_empty()
            {
                self.check_type_arguments(sym.module, span, &expression.arguments, diags);
            }
            self.check_abilities(span, &expression.abilities, diags);
            if let Some(try_info) = &expression.try_info {
                self.check_single_use(module, span, try_info.result, diags);
                self.check_nominal_type(span, try_info.result, &mut BTreeSet::new(), diags);
                if let Some(ConstructorRef::Source(sym)) = try_info.failure.or(try_info.wrapper) {
                    self.check_type_arguments(sym.module, span, &try_info.arguments, diags);
                }
                self.check_abilities(span, &try_info.abilities, diags);
            }
        }
        for pattern in &body.patterns {
            let span = tree.node(pattern.syntax).span;
            self.check_nominal_type(span, pattern.ty, &mut BTreeSet::new(), diags);
            if let Some(ConstructorRef::Source(sym)) = pattern.constructor
                && !pattern.arguments.is_empty()
            {
                self.check_type_arguments(sym.module, span, &pattern.arguments, diags);
            }
            self.check_abilities(span, &pattern.abilities, diags);
        }
        for lam in &body.lambdas {
            if let Some(sc) = &lam.scoped_call
                && let Some(callee) = sc.callee_symbol
            {
                for cap in &lam.cap_captures {
                    let cap_ty = body.binding(cap.binding).ty;
                    self.check_single_use(callee.module, cap.use_span, cap_ty, diags);
                }
            }
        }
    }

    fn check_spec(&mut self, spec: &CheckedSpec, diags: &mut DiagBag) {
        let span = self
            .program
            .modules
            .module(spec.module)
            .syntax
            .tree
            .node(spec.syntax)
            .span;
        let target_mod = spec.subject.map_or(spec.module, |id| {
            self.program.functions[id.index()].symbol.module
        });
        self.check_type_arguments(target_mod, span, &spec.arguments, diags);
        self.check_abilities(span, &spec.abilities, diags);
        self.check_body_with_extra(spec.module, &spec.body, None, diags);
    }
}

fn check_uses(
    program: &CheckedProgram,
    fields: &Fields,
    module: ModuleId,
    uses: impl IntoIterator<Item = (Span, TypeId)>,
    diags: &mut DiagBag,
) {
    let Some(allow) = module_allow(program, module) else {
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
    let mut nominal_params = NominalParams::new();
    for nom in &program.signatures.nominals {
        let args = &program.signatures.types.get(nom.ty).arguments;
        if !args.is_empty() {
            nominal_params.insert(nom.symbol, args.clone());
        }
    }
    for data in &program.signatures.data {
        let source = program.signatures.types.get(data.ty);
        if let Some(owner) = source.owner.as_source() {
            fields
                .entry(owner)
                .or_default()
                .extend(data.fields.iter().map(|field| field.ty));
            if !source.arguments.is_empty() {
                nominal_params
                    .entry(owner)
                    .or_insert_with(|| source.arguments.clone());
            }
        }
    }
    let param_modules = build_param_modules(program, &fields, &nominal_params);
    let mut ctx = CeilingContext {
        program,
        fields: &fields,
        nominal_params: &nominal_params,
        param_modules: &param_modules,
        reported_sites: HashSet::new(),
    };
    for data in &program.signatures.data {
        check_uses(
            program,
            &fields,
            data.symbol.module,
            data.fields.iter().map(|f| (f.annotation_span, f.ty)),
            diags,
        );
        for field in &data.fields {
            ctx.check_nominal_type(field.annotation_span, field.ty, &mut BTreeSet::new(), diags);
        }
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
        ctx.check_spec(spec, diags);
    }
    for function in &program.functions {
        checked_fns.insert(function.symbol);
        ctx.check_body_with_extra(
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
                &fields,
                sym.module,
                std::iter::once((span, ty)),
                diags,
            );
            ctx.check_nominal_type(span, ty, &mut BTreeSet::new(), diags);
        }
    }
    for constant in &program.constants {
        let span = program.interfaces.symbol(constant.symbol).name_span;
        ctx.check_body_with_extra(
            constant.symbol.module,
            &constant.initializer,
            Some((span, constant.ty)),
            diags,
        );
    }
    for service in &program.services {
        let span = program
            .modules
            .module(service.module)
            .syntax
            .tree
            .node(service.syntax)
            .span;
        ctx.check_body_with_extra(
            service.module,
            &service.initializer,
            Some((span, service.state)),
            diags,
        );
        for timer in &service.timers {
            ctx.check_body_with_extra(service.module, &timer.interval, None, diags);
        }
        for promise in &service.promises {
            ctx.check_spec(&promise.spec, diags);
            for anchor in &promise.anchors {
                ctx.check_spec(anchor, diags);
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
