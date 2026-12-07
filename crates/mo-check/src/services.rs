use mo_base::{DiagBag, Diagnostic, SourceMap, Span};
use mo_def::ErrorCode;
use mo_def::limits::{
    MO_LIMIT_PROGRAM_CHECK_WORK, MO_LIMIT_SERVICE_PROMISES, MO_LIMIT_SOURCE_ABILITY_DEPTH,
    MO_LIMIT_SOURCE_TYPE_DEPTH,
};
use mo_syntax::{DURATION_UNITS, NodeId, SyntaxKind};

use crate::abilities::{AbilityArena, AbilityContext};
use crate::captures::check_service_purity;
use crate::checked::{
    CheckedBody, CheckedConstant, CheckedFunction, CheckedProgram, CheckedService,
    CheckedServiceTimer, CheckedServiceTool, CheckedSpec, PurityRule, QueryEntryStatus, QueryInput,
    ServiceReply,
};
use crate::ids::{CheckedFuncId, FuncSigId, ModuleId, SymIdx, SymRef, TypeId};
use crate::infer::{ConstantContext, ProgramServicesView, check_service_value};
use crate::load::ModuleSet;
use crate::modules::ModuleInterfaces;
use crate::service_fixes::report_service_state_error;
use crate::signatures::{Signatures, resolve_service_type};
use crate::types::SourceTypeKind;

fn is_duration_unit(bytes: &[u8]) -> bool {
    for &plural in &DURATION_UNITS {
        let pb = plural.as_bytes();
        if bytes == pb || (pb.len() > 1 && bytes == &pb[..pb.len() - 1]) {
            return true;
        }
    }
    false
}

struct ServiceCheck<'a> {
    modules: &'a ModuleSet,
    interfaces: &'a ModuleInterfaces,
    signatures: &'a mut Signatures,
    abilities_arena: &'a mut AbilityArena,
    sig_to_func: &'a [CheckedFuncId],
    diags: &'a mut DiagBag,
    arena_remaining: &'a mut usize,
    span: Span,
    equal: Vec<(TypeId, TypeId)>,
    visible: Vec<TypeId>,
    named: Vec<bool>,
    failed: bool,
}

impl<'a> ServiceCheck<'a> {
    fn report(
        &mut self,
        code: ErrorCode,
        message: &'static str,
        reason: Option<&'static str>,
    ) -> bool {
        if !self.failed {
            let mut diag = Diagnostic::new(code, self.span, message).with_primary_text(message);
            if let Some(r) = reason {
                diag = diag.with_reason(r);
            }
            let _ = self.diags.push(diag);
        }
        self.failed = true;
        false
    }

    fn work(&mut self, amount: usize) -> bool {
        if self.failed {
            return false;
        }
        let amt = amount as u64;
        if amt > MO_LIMIT_PROGRAM_CHECK_WORK.saturating_sub(self.signatures.work) {
            return self.report(
                ErrorCode::CheckProgramWork,
                "the program needs too much service-checking work",
                None,
            );
        }
        self.signatures.work += amt;
        true
    }

    fn allocate(&mut self, count: usize, size: usize) -> bool {
        if self.failed {
            return false;
        }
        let bytes = count.saturating_mul(size);
        let aligned = bytes.checked_add(7).map_or(usize::MAX, |n| n & !7usize);
        if aligned > *self.arena_remaining {
            return self.report(
                ErrorCode::CheckNoMemory,
                "the checking arena has no room",
                None,
            );
        }
        *self.arena_remaining -= aligned;
        true
    }

    fn same(&mut self, left: TypeId, right: TypeId, depth: u32) -> bool {
        if !self.work(1) {
            return false;
        }
        if u64::from(depth) > MO_LIMIT_SOURCE_TYPE_DEPTH {
            return self.report(
                ErrorCode::CheckTypeDepth,
                "the type is nested too deeply",
                None,
            );
        }
        if left == right {
            return true;
        }
        let same_head = {
            let l = self.signatures.types.get(left);
            let r = self.signatures.types.get(right);
            l.kind == r.kind
                && l.module == r.module
                && l.owner == r.owner
                && l.arguments.len() == r.arguments.len()
                && l.name == r.name
        };
        if !same_head {
            return false;
        }
        for i in 0..self.equal.len() {
            if !self.work(1) {
                return false;
            }
            if self.equal[i] == (left, right) {
                return true;
            }
        }
        let arity = self.signatures.types.get(left).arguments.len();
        for i in 0..arity {
            let la = self.signatures.types.get(left).arguments[i];
            let ra = self.signatures.types.get(right).arguments[i];
            if !self.same(la, ra, depth + 1) {
                return false;
            }
        }
        if !self.allocate(1, 24) {
            return false;
        }
        self.equal.push((left, right));
        true
    }

    fn native(&self, ty: TypeId, name: &str) -> bool {
        self.signatures.types.get(ty).is_builtin_named(name)
    }

    fn update_pair(&mut self, ty: TypeId, state: TypeId) -> bool {
        let (is_pair, arg0) = {
            let t = self.signatures.types.get(ty);
            (
                t.kind == SourceTypeKind::Tuple && t.arguments.len() == 2,
                t.arguments.first().copied(),
            )
        };
        is_pair && arg0.is_some_and(|a0| self.same(a0, state, 0))
    }

    fn visible(&mut self, service_mod: ModuleId, ty: TypeId, depth: u32) -> bool {
        if !self.work(1) {
            return false;
        }
        if u64::from(depth) > MO_LIMIT_SOURCE_ABILITY_DEPTH {
            return self.report(
                ErrorCode::CheckAbilityDepth,
                "the type is nested too deeply",
                None,
            );
        }
        for i in 0..self.visible.len() {
            if !self.work(1) {
                return false;
            }
            if self.visible[i] == ty {
                return true;
            }
        }
        if !self.allocate(1, 16) {
            return false;
        }
        self.visible.push(ty);
        let (kind, owner, args) = {
            let t = self.signatures.types.get(ty);
            (t.kind, t.owner, t.arguments.clone())
        };
        if kind == SourceTypeKind::Named
            && let Some(owner_sym) = owner.as_source()
        {
            let sym = self.interfaces.symbol(owner_sym);
            if sym.module != service_mod && !sym.insides {
                return self.report(
                    ErrorCode::ServiceHiddenType,
                    "a service tool uses a hidden type",
                    Some(
                        "A service tool cannot accept or return a type whose fields or cases are \
                         hidden from this module. Expose the type with (..) or use a public type \
                         (reference 11.5).",
                    ),
                );
            }
        }
        for arg_ty in args {
            if !self.visible(service_mod, arg_ty, depth + 1) {
                return false;
            }
        }
        if kind != SourceTypeKind::Named {
            return true;
        }
        let Some(owner_sym) = owner.as_source() else {
            return true;
        };
        let sym = self.interfaces.symbol(owner_sym);
        let is_enum = sym.decl_kind == SyntaxKind::Enum;
        let case_refs: Vec<SymRef> = if is_enum {
            sym.cases
                .iter()
                .map(|&c| SymRef::new(sym.module, c))
                .collect()
        } else {
            vec![owner_sym]
        };
        for cref in case_refs {
            if !self.work(1) {
                return false;
            }
            let field_types: Vec<TypeId> = self
                .signatures
                .data_signature_by_symbol(cref)
                .map(|(_, d)| {
                    (0..d.fields.len())
                        .map(|j| d.field_by_index(j).ty)
                        .collect()
                })
                .unwrap_or_default();
            for fty in field_types {
                if !self.visible(service_mod, fty, depth + 1) {
                    return false;
                }
            }
        }
        true
    }

    fn handler(
        &mut self,
        service_mod: ModuleId,
        service_state: TypeId,
        name: NodeId,
        timer: bool,
    ) -> Option<(CheckedFuncId, ServiceReply)> {
        let tree = &self.modules.module(service_mod).syntax.tree;
        self.span = tree.node(name).span;
        let scope = self.interfaces.scope(service_mod);
        let name_bytes = tree.node_text(name)?;
        let mut selected: Option<FuncSigId> = None;
        if let Some(group_idx) = scope.find_symbol_index(name_bytes) {
            let slot = group_idx.index();
            if self.named[slot] {
                let _ = self.report(
                    ErrorCode::ServiceBlock,
                    "a service names a handler twice",
                    Some(
                        "Each function is named at most once in a service block (reference 11.5).",
                    ),
                );
                return None;
            }
            self.named[slot] = true;
            let overload_count = scope.symbol(group_idx).overload_count;
            for i in 0..overload_count {
                if !self.work(1) {
                    return None;
                }
                let cand_ref = SymRef::new(service_mod, SymIdx(group_idx.0 + i));
                let cand_info = self
                    .signatures
                    .function_signature_by_symbol(cand_ref)
                    .and_then(|(id, f)| f.ty.map(|t| (id, t)));
                let Some((cand_id, cand_ty)) = cand_info else {
                    continue;
                };
                let (arity, arg0) = {
                    let t = self.signatures.types.get(cand_ty);
                    (t.arguments.len(), t.arguments.first().copied())
                };
                if arity < 2 || !arg0.is_some_and(|a0| self.same(a0, service_state, 0)) {
                    continue;
                }
                debug_assert!(selected.is_none());
                selected = Some(cand_id);
            }
        }
        if self.failed {
            return None;
        }
        let Some(sig_id) = selected else {
            let _ = self.report(
                ErrorCode::ServiceHandler,
                "a service handler has no matching local function",
                Some(
                    "A handler is a function in this module whose first parameter exactly matches \
                     the service state type (reference 11.5).",
                ),
            );
            return None;
        };
        let fn_ty_id = self.signatures.functions[sig_id.index()].ty?;
        let (params_mask, fn_args) = {
            let t = self.signatures.types.get(fn_ty_id);
            (t.parameters, t.arguments.clone())
        };
        if params_mask != 0 {
            let _ = self.report(
                ErrorCode::ServiceHandler,
                "a service handler is generic",
                Some(
                    "Tools and timers have concrete signatures; call generic helpers through \
                     concrete wrappers (reference 11.5).",
                ),
            );
            return None;
        }
        if fn_args.len() < 3 || !self.native(fn_args[1], "Time") {
            let _ = self.report(
                ErrorCode::ServiceHandler,
                "a service handler has the wrong parameters",
                Some(
                    "A tool starts with (State, Time); a timer takes exactly (State, Time) \
                     (reference 11.5).",
                ),
            );
            return None;
        }
        let result = fn_args[fn_args.len() - 1];
        let bare = self.same(result, service_state, 0);
        if self.failed {
            return None;
        }
        if timer && (fn_args.len() != 3 || !bare) {
            let _ = self.report(
                ErrorCode::ServiceHandler,
                "a timer handler has the wrong signature",
                Some("A timer takes exactly (State, Time) and returns State (reference 11.5)."),
            );
            return None;
        }
        for &arg_ty in &fn_args {
            if !check_service_purity(
                self.modules,
                self.interfaces,
                self.signatures,
                self.abilities_arena,
                arg_ty,
                self.span,
                PurityRule::Service,
                self.diags,
            ) {
                return None;
            }
        }
        let fn_id = self.sig_to_func[sig_id.index()];
        let reply = if self.update_pair(result, service_state) {
            ServiceReply::Update
        } else if self.native(result, "Result")
            && self
                .signatures
                .types
                .get(result)
                .arguments
                .first()
                .copied()
                .is_some_and(|ok_ty| self.update_pair(ok_ty, service_state))
        {
            ServiceReply::ResultUpdate
        } else {
            ServiceReply::ReadOnly
        };
        if self.failed {
            return None;
        }
        Some((fn_id, reply))
    }

    fn interval(&mut self, module: ModuleId, value: NodeId) -> bool {
        let tree = &self.modules.module(module).syntax.tree;
        let vnode = tree.node(value);
        self.span = vnode.span;
        let mut valid = vnode.kind == SyntaxKind::FieldAccess
            && vnode.children.len() == 2
            && vnode.children[0].is_some_and(|c0| tree.node(c0).kind == SyntaxKind::Int);
        if valid && let (Some(number), Some(unit)) = (vnode.children[0], vnode.children[1]) {
            let unit_bytes = tree.node_text(unit).unwrap_or(&[]);
            valid = is_duration_unit(unit_bytes);
            let num_bytes = tree.node_text(number).unwrap_or(&[]);
            let start = if num_bytes.len() > 2
                && num_bytes[0] == b'0'
                && matches!(num_bytes[1], b'x' | b'b')
            {
                2usize
            } else {
                0usize
            };
            let mut positive = false;
            for &c in &num_bytes[start..] {
                if !self.work(1) {
                    return false;
                }
                positive = positive || (c != b'0' && c != b'_');
            }
            valid = valid && positive;
        }
        valid
            || self.report(
                ErrorCode::ServiceValue,
                "a service timer needs a positive duration literal",
                Some(
                    "Use a duration literal with a whole number of at least 1, such as 1.minute \
                     (reference 11.5).",
                ),
            )
    }

    fn check_service_decl(
        &mut self,
        service: &mut CheckedService,
        state_clause: NodeId,
        tools_clause: NodeId,
    ) -> bool {
        let module = service.module;
        let tree = &self.modules.module(module).syntax.tree;
        self.span = tree.node(state_clause).span;
        let Some(state_ty) = resolve_service_type(
            self.modules,
            self.interfaces,
            self.signatures,
            module,
            state_clause,
            self.diags,
        ) else {
            return false;
        };
        service.state = state_ty;

        let abil_err = {
            let arena = std::mem::take(self.abilities_arena);
            let mut ctx = AbilityContext::with_arena(arena, self.interfaces, self.signatures, 0);
            let ok = ctx.check_type_abilities(state_ty);
            let (arena, _cache, _work, err) = ctx.into_parts();
            *self.abilities_arena = arena;
            if ok { None } else { err }
        };
        if let Some(err) = abil_err {
            if !self.failed {
                let mut diag = Diagnostic::new(err.code, self.span, err.message.clone())
                    .with_primary_text(err.message);
                if let Some(r) = err.reason {
                    diag = diag.with_reason(r);
                }
                let _ = self.diags.push(diag);
            }
            self.failed = true;
            return false;
        }
        if !check_service_purity(
            self.modules,
            self.interfaces,
            self.signatures,
            self.abilities_arena,
            state_ty,
            self.span,
            PurityRule::Service,
            self.diags,
        ) {
            return false;
        }
        let Some(tool_list_nid) = tree.node(tools_clause).children.first().copied().flatten()
        else {
            return false;
        };
        let tool_nodes = tree.node(tool_list_nid).children.clone();
        let mut checked_tools = Vec::with_capacity(tool_nodes.len());
        for ch in tool_nodes {
            let Some(tname) = ch else {
                return false;
            };
            let Some((func_id, reply)) = self.handler(module, state_ty, tname, false) else {
                return false;
            };
            checked_tools.push(CheckedServiceTool {
                name: tname,
                function: func_id,
                reply,
            });
        }
        service.tools = checked_tools;

        let Some(clauses_nid) = tree.node(service.syntax).children.get(1).copied().flatten() else {
            return false;
        };
        let clauses = tree.node(clauses_nid).children.clone();
        let mut timers = Vec::new();
        for ch in clauses {
            if !self.work(1) {
                return false;
            }
            let Some(clause) = ch else {
                continue;
            };
            if tree.node(clause).kind != SyntaxKind::ServiceEvery {
                continue;
            }
            let Some(dur_nid) = tree.node(clause).children.first().copied().flatten() else {
                return false;
            };
            let Some(fn_nid) = tree.node(clause).children.get(1).copied().flatten() else {
                return false;
            };
            if !self.interval(module, dur_nid) {
                return false;
            }
            let Some((func_id, _)) = self.handler(module, state_ty, fn_nid, true) else {
                return false;
            };
            timers.push(CheckedServiceTimer {
                syntax: clause,
                function: func_id,
                interval: CheckedBody::default(),
            });
        }
        service.timers = timers;
        true
    }
}

#[must_use]
pub(crate) fn prepare_services(
    modules: &ModuleSet,
    interfaces: &ModuleInterfaces,
    signatures: &mut Signatures,
    abilities_arena: &mut AbilityArena,
    sig_to_func: &[CheckedFuncId],
    diags: &mut DiagBag,
    arena_remaining: &mut usize,
) -> Option<Vec<CheckedService>> {
    let mut p = ServiceCheck {
        modules,
        interfaces,
        signatures,
        abilities_arena,
        sig_to_func,
        diags,
        arena_remaining,
        span: modules.modules[0].syntax.span,
        equal: Vec::new(),
        visible: Vec::new(),
        named: Vec::new(),
        failed: false,
    };

    let mut services: Vec<CheckedService> = Vec::new();
    for (m, module) in modules.modules.iter().enumerate() {
        let mid = ModuleId(m as u32);
        let tree = &module.syntax.tree;
        let Some(items_nid) = tree
            .node(module.syntax.root)
            .children
            .get(1)
            .copied()
            .flatten()
        else {
            continue;
        };
        let mut syntax: Option<NodeId> = None;
        for &ch in &tree.node(items_nid).children {
            if !p.work(1) {
                return None;
            }
            let Some(item) = ch else {
                continue;
            };
            let k = tree.node(item).kind;
            if k != SyntaxKind::Actor {
                continue;
            }
            p.span = tree.node(item).span;
            if syntax.is_some() {
                let _ = p.report(
                    ErrorCode::ActorBlock,
                    "a module declares more than one actor",
                    Some("Put additional actors in their own modules and import them (reference 11.7)."),
                );
                return None;
            }
            syntax = Some(item);
        }
        let Some(svc_syntax) = syntax else {
            continue;
        };
        let is_durable = tree
            .node(svc_syntax)
            .children
            .get(2)
            .copied()
            .flatten()
            .is_some();
        let aname = tree.node(svc_syntax).children.first().copied().flatten()?;
        let abytes = tree.node_text(aname)?;
        let idx = interfaces.scope(mid).find_symbol_index(abytes)?;
        let actor_symbol = SymRef::new(mid, idx);

        let mut svc = CheckedService {
            syntax: svc_syntax,
            module: mid,
            is_durable,
            actor_symbol,
            state: TypeId(0),
            initializer: CheckedBody::default(),
            tools: Vec::new(),
            timers: Vec::new(),
            promises: Vec::new(),
        };

        p.span = tree.node(svc_syntax).span;
        let clauses_nid = tree.node(svc_syntax).children.get(1).copied().flatten()?;
        let clauses = tree.node(clauses_nid).children.clone();
        let mut stage = 0u32;
        let mut state_clause: Option<NodeId> = None;
        let mut tools_clause: Option<NodeId> = None;
        let mut tool_count = 0usize;
        let mut promise_count = 0u64;

        for ch in clauses {
            let Some(clause) = ch else {
                continue;
            };
            p.span = tree.node(clause).span;
            if !p.work(1) {
                return None;
            }
            match (stage, tree.node(clause).kind) {
                (0, SyntaxKind::ServiceState) => {
                    state_clause = Some(clause);
                    stage = 1;
                }
                (1, SyntaxKind::ActorCalls) => {
                    tools_clause = Some(clause);
                    tool_count = tree
                        .node(clause)
                        .children
                        .first()
                        .copied()
                        .flatten()
                        .map_or(0, |c| tree.node(c).children.len());
                    stage = 2;
                }
                (2, SyntaxKind::ServiceEvery) => {}
                (2 | 3, SyntaxKind::Promise) => {
                    stage = 3;
                    promise_count += 1;
                    if promise_count > MO_LIMIT_SERVICE_PROMISES {
                        let _ = p.report(
                            ErrorCode::TooManyServicePromises,
                            "an actor has too many promises",
                            Some("An actor has at most 64 promises."),
                        );
                        return None;
                    }
                }
                _ => {
                    let _ = p.report(
                        ErrorCode::ActorBlock,
                        "an actor clause is repeated or out of order",
                        Some(
                            "Write state, calls, zero or more every clauses, then any \
                             promises, in that order (reference 11.7).",
                        ),
                    );
                    return None;
                }
            }
        }
        if stage < 2 || tool_count == 0 {
            p.span = tree.node(svc_syntax).span;
            let _ = p.report(
                ErrorCode::ActorBlock,
                "an actor is missing a required clause",
                Some(
                    "An actor needs one state clause and one nonempty calls clause, in that \
                     order (reference 11.7).",
                ),
            );
            return None;
        }

        let sym_count = interfaces.scope(mid).symbols.len();
        p.named = vec![false; sym_count];
        let state_c = state_clause?;
        let tools_c = tools_clause?;
        if !p.check_service_decl(&mut svc, state_c, tools_c) {
            return None;
        }
        services.push(svc);
    }
    Some(services)
}

#[expect(
    clippy::too_many_arguments,
    reason = "service checking mirrors C mo_check_services and threads shared checker state"
)]
#[must_use]
pub(crate) fn check_services(
    sources: Option<&SourceMap>,
    modules: &ModuleSet,
    interfaces: &ModuleInterfaces,
    signatures: &mut Signatures,
    abilities_arena: &mut AbilityArena,
    constants: &mut ConstantContext,
    services: &mut [CheckedService],
    function_sigs: &[FuncSigId],
    functions: &[CheckedFunction],
    raw_constants: &[CheckedConstant],
    specs: &[CheckedSpec],
    diags: &mut DiagBag,
    arena_remaining: &mut usize,
) -> bool {
    let duration_ty = signatures.types.intern_builtin("Duration");
    let svc_count = services.len();

    for i in 0..svc_count {
        let (module, syntax, state_ty) =
            (services[i].module, services[i].syntax, services[i].state);
        let tree = &modules.module(module).syntax.tree;
        let state_clause = tree
            .node(syntax)
            .children
            .get(1)
            .copied()
            .flatten()
            .and_then(|cl| tree.node(cl).children.first().copied().flatten());
        let Some(sc_nid) = state_clause else {
            return false;
        };
        let mut init_body = CheckedBody::default();
        let ok = {
            let view = ProgramServicesView {
                services,
                function_sigs,
            };
            check_service_value(
                modules,
                interfaces,
                signatures,
                abilities_arena,
                Some(constants),
                Some(view),
                module,
                sc_nid,
                state_ty,
                diags,
                arena_remaining,
                &mut init_body,
            )
        };
        if !ok {
            return false;
        }
        services[i].initializer = init_body;

        let tool_list: Vec<(NodeId, CheckedFuncId)> = services[i]
            .tools
            .iter()
            .map(|t| (t.name, t.function))
            .collect();
        for (tool_name, tool_func) in tool_list {
            let sig_id = functions[tool_func.index()].signature;
            let Some(sig_ty) = signatures.functions[sig_id.index()].ty else {
                return false;
            };
            let Some(&result_ty) = signatures.types.get(sig_ty).arguments.last() else {
                return false;
            };
            let mut p = ServiceCheck {
                modules,
                interfaces,
                signatures,
                abilities_arena,
                sig_to_func: &[],
                diags,
                arena_remaining,
                span: tree.node(tool_name).span,
                equal: Vec::new(),
                visible: Vec::new(),
                named: Vec::new(),
                failed: false,
            };
            let bare = p.same(result_ty, state_ty, 0);
            let wrapped = p.native(result_ty, "Result")
                && p.signatures
                    .types
                    .get(result_ty)
                    .arguments
                    .first()
                    .copied()
                    .is_some_and(|ok_ty| p.same(ok_ty, state_ty, 0));
            if p.failed {
                return false;
            }
            if bare || wrapped {
                let tool_span = tree.node(tool_name).span;
                if let Some(src) = sources {
                    report_service_state_error(
                        src,
                        modules,
                        interfaces,
                        signatures,
                        functions,
                        raw_constants,
                        specs,
                        services,
                        tool_name,
                        tool_span,
                        tool_func,
                        wrapped,
                        diags,
                    );
                } else {
                    let msg = "a service tool returns only its state";
                    let _ = diags.push(
                        Diagnostic::new(ErrorCode::ServiceStateResult, tool_span, msg)
                            .with_primary_text(msg),
                    );
                }
                return false;
            }
        }

        let timer_syntaxes: Vec<NodeId> = services[i].timers.iter().map(|t| t.syntax).collect();
        for (j, timer_syntax) in timer_syntaxes.into_iter().enumerate() {
            let mut interval_body = CheckedBody::default();
            let ok = {
                let view = ProgramServicesView {
                    services,
                    function_sigs,
                };
                check_service_value(
                    modules,
                    interfaces,
                    signatures,
                    abilities_arena,
                    Some(constants),
                    Some(view),
                    module,
                    timer_syntax,
                    duration_ty,
                    diags,
                    arena_remaining,
                    &mut interval_body,
                )
            };
            if !ok {
                return false;
            }
            services[i].timers[j].interval = interval_body;
        }
    }

    for service in services.iter().take(svc_count) {
        let module = service.module;
        let tree = &modules.module(module).syntax.tree;
        let mut p = ServiceCheck {
            modules,
            interfaces,
            signatures,
            abilities_arena,
            sig_to_func: &[],
            diags,
            arena_remaining,
            span: Span::NONE,
            equal: Vec::new(),
            visible: Vec::new(),
            named: Vec::new(),
            failed: false,
        };
        for tool in &service.tools {
            let name_nid = tool.name;
            p.span = tree.node(name_nid).span;
            if let Some(bytes) = tree.node_text(name_nid)
                && bytes.last() == Some(&b'?')
            {
                return p.report(
                    ErrorCode::ServiceToolName,
                    "a service tool name ends in ?",
                    Some(
                        "Service tool names cannot end in ?. Rename the function, for example \
                         from paid? to is_paid (reference 11.5).",
                    ),
                );
            }
            let sig_id = functions[tool.function.index()].signature;
            let Some(sig_ty) = p.signatures.functions[sig_id.index()].ty else {
                return false;
            };
            let fn_args = p.signatures.types.get(sig_ty).arguments.clone();
            for &arg_ty in fn_args.iter().skip(2).take(fn_args.len().saturating_sub(3)) {
                if !p.visible(module, arg_ty, 0) {
                    return false;
                }
            }
            let mut result = fn_args[fn_args.len() - 1];
            let mut error_ty = None;
            if p.native(result, "Result") {
                let rargs = p.signatures.types.get(result).arguments.clone();
                error_ty = Some(rargs[1]);
                result = rargs[0];
            }
            if tool.reply != ServiceReply::ReadOnly {
                result = p.signatures.types.get(result).arguments[1];
            }
            if !p.visible(module, result, 0) {
                return false;
            }
            if let Some(err) = error_ty
                && !p.visible(module, err, 0)
            {
                return false;
            }
        }
    }

    true
}

fn refuse_query(
    p: &mut ServiceCheck<'_>,
    code: ErrorCode,
    message: &'static str,
    reason: &'static str,
) -> QueryEntryStatus {
    let _ = p.report(code, message, Some(reason));
    QueryEntryStatus::Refused
}

fn find_durable_actor_parts(
    modules: &ModuleSet,
    interfaces: &ModuleInterfaces,
    services: &[CheckedService],
    actor: Option<&[u8]>,
) -> Result<usize, (&'static str, &'static str)> {
    let actor_matches = |s: &CheckedService, target: &[u8]| -> bool {
        let aname = interfaces.symbol(s.actor_symbol).name.as_bytes();
        if aname == target {
            return true;
        }
        let mname = modules.module(s.module).name.as_bytes();
        target.len() == mname.len() + 1 + aname.len()
            && target.starts_with(mname)
            && target[mname.len()] == b'.'
            && &target[mname.len() + 1..] == aname
    };

    if let Some(target) = actor {
        let mut matched: Option<usize> = None;
        for (i, s) in services.iter().enumerate() {
            if actor_matches(s, target) {
                if matched.is_some() {
                    return Err((
                        "multiple actors have that name",
                        "Qualify the actor name as ModuleName.ActorName.",
                    ));
                }
                matched = Some(i);
            }
        }
        if matched.is_none() {
            for (i, s) in services.iter().enumerate() {
                if modules.module(s.module).name.as_bytes() == target {
                    if matched.is_some() {
                        matched = None;
                        break;
                    }
                    matched = Some(i);
                }
            }
        }
        let Some(idx) = matched else {
            return Err((
                "the program has no matching actor",
                "Pass the name of a durable actor declared in this program.",
            ));
        };
        if !services[idx].is_durable {
            return Err((
                "the actor is not durable",
                "Declare the actor with durable actor Name ... end to persist state and support queries or migrations.",
            ));
        }
        return Ok(idx);
    }

    let mut durable_idx: Option<usize> = None;
    for (i, s) in services.iter().enumerate() {
        if s.is_durable {
            if durable_idx.is_some() {
                return Err((
                    "the program declares multiple durable actors",
                    "Specify which durable actor to inspect or migrate with --actor NAME.",
                ));
            }
            durable_idx = Some(i);
        }
    }
    if let Some(idx) = durable_idx {
        return Ok(idx);
    }
    if !services.is_empty() {
        return Err((
            "the program has no durable actor",
            "Only durable actor declarations persist state; change actor Name to durable actor Name.",
        ));
    }
    Err((
        "the program has no durable actor",
        "Declare a durable actor Name ... end in this program.",
    ))
}

pub fn find_durable_actor(
    program: &CheckedProgram,
    actor: Option<&[u8]>,
) -> Result<usize, (&'static str, &'static str)> {
    find_durable_actor_parts(
        &program.modules,
        &program.interfaces,
        &program.services,
        actor,
    )
}

#[must_use]
pub fn check_query_entry(
    program: &mut CheckedProgram,
    name: &[u8],
    input: QueryInput,
    handler: Option<CheckedFuncId>,
    diags: &mut DiagBag,
) -> QueryEntryStatus {
    check_query_entry_for_actor(program, name, input, handler, None, diags)
}

#[must_use]
pub fn check_query_entry_for_actor(
    program: &mut CheckedProgram,
    name: &[u8],
    input: QueryInput,
    handler: Option<CheckedFuncId>,
    actor: Option<&[u8]>,
    diags: &mut DiagBag,
) -> QueryEntryStatus {
    debug_assert_eq!(input == QueryInput::Failure, handler.is_some());
    let mut arena_remaining = usize::MAX / 2;
    let mut p = ServiceCheck {
        modules: &program.modules,
        interfaces: &program.interfaces,
        signatures: &mut program.signatures,
        abilities_arena: &mut program.abilities,
        sig_to_func: &[],
        diags,
        arena_remaining: &mut arena_remaining,
        span: program.modules.modules[0].syntax.span,
        equal: Vec::new(),
        visible: Vec::new(),
        named: Vec::new(),
        failed: false,
    };
    if !p.work(name.len()) {
        return QueryEntryStatus::Refused;
    }
    let mut dot = name.len();
    while dot > 0 && name[dot - 1] != b'.' {
        dot -= 1;
    }
    let module = if dot != 0 {
        let mut found = None;
        for i in 0..p.modules.len() {
            if !p.work(dot) {
                return QueryEntryStatus::Refused;
            }
            if p.modules.modules[i].name.as_bytes() == &name[..dot - 1] {
                found = Some(ModuleId(i as u32));
            }
        }
        let Some(mid) = found else {
            return QueryEntryStatus::NoModule;
        };
        mid
    } else {
        ModuleId(0)
    };
    let scope = p.interfaces.scope(module);
    let Some(group_idx) = scope.find_symbol_index(&name[dot..]) else {
        return QueryEntryStatus::NoFunction;
    };
    let group_sym = scope.symbol(group_idx);
    if group_sym.decl_kind != SyntaxKind::Fn {
        return QueryEntryStatus::NoFunction;
    }
    p.span = group_sym.name_span;
    let svc_idx = match find_durable_actor_parts(p.modules, p.interfaces, &program.services, actor)
    {
        Ok(idx) => idx,
        Err((msg, hint)) => {
            return refuse_query(&mut p, ErrorCode::QueryState, msg, hint);
        }
    };
    let svc_state = program.services[svc_idx].state;
    let mut selected: Option<FuncSigId> = None;
    for i in 0..group_sym.overload_count {
        if !p.work(1) {
            return QueryEntryStatus::Refused;
        }
        let cand_ref = SymRef::new(module, SymIdx(group_idx.0 + i));
        let Some((cand_id, cand_sig)) = p.signatures.function_signature_by_symbol(cand_ref) else {
            continue;
        };
        let Some(cand_ty) = cand_sig.ty else {
            continue;
        };
        let (arity, arg0) = {
            let t = p.signatures.types.get(cand_ty);
            (t.arguments.len(), t.arguments.first().copied())
        };
        if arity < 2 || !arg0.is_some_and(|a0| p.same(a0, svc_state, 0)) {
            continue;
        }
        selected = Some(cand_id);
    }
    if p.failed {
        return QueryEntryStatus::Refused;
    }
    if selected.is_none() && group_sym.overload_count == 1 {
        selected = p
            .signatures
            .function_signature_by_symbol(SymRef::new(module, group_idx))
            .map(|(id, _)| id);
    }
    let Some(sig_id) = selected else {
        return refuse_query(
            &mut p,
            ErrorCode::QueryState,
            "no overload of the query's function takes the service state",
            "A query's function takes the state type of the main module's service as its \
             first parameter.",
        );
    };
    let s = &p.signatures.functions[sig_id.index()];
    let fn_sym = s.function;
    let Some(fn_ty_id) = s.ty else {
        return QueryEntryStatus::Refused;
    };
    p.span = p.interfaces.symbol(fn_sym).name_span;
    let (params_mask, fn_args) = {
        let t = p.signatures.types.get(fn_ty_id);
        (t.parameters, t.arguments.clone())
    };
    if params_mask != 0 {
        return refuse_query(
            &mut p,
            ErrorCode::QueryGeneric,
            "a query's function is generic",
            "A query runs a compiled function, and only the instances a program uses of a \
             generic function are compiled. Query a function with concrete types that calls it.",
        );
    }
    for &arg_ty in &fn_args {
        if !check_service_purity(
            p.modules,
            p.interfaces,
            p.signatures,
            p.abilities_arena,
            arg_ty,
            p.span,
            PurityRule::Query,
            p.diags,
        ) {
            return QueryEntryStatus::Refused;
        }
    }
    let takes_state = fn_args.len() >= 2 && p.same(fn_args[0], svc_state, 0);
    if p.failed {
        return QueryEntryStatus::Refused;
    }
    if !takes_state {
        return refuse_query(
            &mut p,
            ErrorCode::QueryState,
            "a query's function does not take the service state first",
            "A query's first parameter is exactly the state type of the main module's service.",
        );
    }
    match input {
        QueryInput::State => {
            if fn_args.len() != 2 {
                return refuse_query(
                    &mut p,
                    ErrorCode::QueryInputs,
                    "a state query's function takes more than the state",
                    "A query over an exported state is given the state alone.",
                );
            }
        }
        QueryInput::Failure => {
            let Some(h_id) = handler else {
                return QueryEntryStatus::Refused;
            };
            let expected_sig = program.functions[h_id.index()].signature;
            let Some(expected_ty) = p.signatures.functions[expected_sig.index()].ty else {
                return QueryEntryStatus::Refused;
            };
            let expected_args = p.signatures.types.get(expected_ty).arguments.clone();
            let mut matched = fn_args.len() == expected_args.len();
            for i in 1..fn_args.len().saturating_sub(1) {
                if !matched {
                    break;
                }
                matched = p.same(fn_args[i], expected_args[i], 0);
            }
            if p.failed {
                return QueryEntryStatus::Refused;
            }
            if !matched {
                return refuse_query(
                    &mut p,
                    ErrorCode::QueryInputs,
                    "a failure query's function does not take the failure's inputs",
                    "A query over a failure takes the state, then Time, then the handler's \
                     arguments, with the same types in the same order.",
                );
            }
        }
    }
    let mut found_fn = None;
    for (i, func) in program.functions.iter().enumerate() {
        if !p.work(1) {
            return QueryEntryStatus::Refused;
        }
        if func.signature == sig_id {
            found_fn = Some(CheckedFuncId(i as u32));
        }
    }
    match found_fn {
        Some(id) => QueryEntryStatus::Accepted(id),
        None => QueryEntryStatus::Refused,
    }
}

#[must_use]
pub fn check_migration_entry(
    program: &mut CheckedProgram,
    name: &[u8],
    old_state: TypeId,
    diags: &mut DiagBag,
) -> QueryEntryStatus {
    check_migration_entry_for_actor(program, name, old_state, None, diags)
}

#[must_use]
pub fn check_migration_entry_for_actor(
    program: &mut CheckedProgram,
    name: &[u8],
    old_state: TypeId,
    actor: Option<&[u8]>,
    diags: &mut DiagBag,
) -> QueryEntryStatus {
    let mut arena_remaining = usize::MAX / 2;
    let mut p = ServiceCheck {
        modules: &program.modules,
        interfaces: &program.interfaces,
        signatures: &mut program.signatures,
        abilities_arena: &mut program.abilities,
        sig_to_func: &[],
        diags,
        arena_remaining: &mut arena_remaining,
        span: program.modules.modules[0].syntax.span,
        equal: Vec::new(),
        visible: Vec::new(),
        named: Vec::new(),
        failed: false,
    };
    if !p.work(name.len()) {
        return QueryEntryStatus::Refused;
    }
    let mut dot = name.len();
    while dot > 0 && name[dot - 1] != b'.' {
        dot -= 1;
    }
    let module = if dot != 0 {
        let mut found = None;
        for i in 0..p.modules.len() {
            if !p.work(dot) {
                return QueryEntryStatus::Refused;
            }
            if p.modules.modules[i].name.as_bytes() == &name[..dot - 1] {
                found = Some(ModuleId(i as u32));
            }
        }
        let Some(mid) = found else {
            return QueryEntryStatus::NoModule;
        };
        mid
    } else {
        ModuleId(0)
    };
    let scope = p.interfaces.scope(module);
    let Some(group_idx) = scope.find_symbol_index(&name[dot..]) else {
        return QueryEntryStatus::NoFunction;
    };
    let group_sym = scope.symbol(group_idx);
    if group_sym.decl_kind != SyntaxKind::Fn {
        return QueryEntryStatus::NoFunction;
    }
    p.span = group_sym.name_span;
    let svc_idx = match find_durable_actor_parts(p.modules, p.interfaces, &program.services, actor)
    {
        Ok(idx) => idx,
        Err((msg, hint)) => {
            return refuse_query(&mut p, ErrorCode::UpgradeMigrationSignature, msg, hint);
        }
    };
    let svc_state = program.services[svc_idx].state;
    let mut selected: Option<FuncSigId> = None;
    for i in 0..group_sym.overload_count {
        if !p.work(1) {
            return QueryEntryStatus::Refused;
        }
        let cand_ref = SymRef::new(module, SymIdx(group_idx.0 + i));
        let Some((cand_id, cand_sig)) = p.signatures.function_signature_by_symbol(cand_ref) else {
            continue;
        };
        let Some(cand_ty) = cand_sig.ty else {
            continue;
        };
        let (arity, arg0) = {
            let t = p.signatures.types.get(cand_ty);
            (t.arguments.len(), t.arguments.first().copied())
        };
        if arity < 2 || !arg0.is_some_and(|a0| p.same(a0, old_state, 0)) {
            continue;
        }
        selected = Some(cand_id);
    }
    if p.failed {
        return QueryEntryStatus::Refused;
    }
    if selected.is_none() && group_sym.overload_count == 1 {
        selected = p
            .signatures
            .function_signature_by_symbol(SymRef::new(module, group_idx))
            .map(|(id, _)| id);
    }
    let Some(sig_id) = selected else {
        return refuse_query(
            &mut p,
            ErrorCode::UpgradeMigrationSignature,
            "no overload of the migration's function takes the service state",
            "A migration's function takes the supplied old state as its first parameter.",
        );
    };
    let s = &p.signatures.functions[sig_id.index()];
    let fn_sym = s.function;
    let Some(fn_ty_id) = s.ty else {
        return QueryEntryStatus::Refused;
    };
    p.span = p.interfaces.symbol(fn_sym).name_span;
    let (params_mask, fn_args) = {
        let t = p.signatures.types.get(fn_ty_id);
        (t.parameters, t.arguments.clone())
    };
    if params_mask != 0 {
        return refuse_query(
            &mut p,
            ErrorCode::UpgradeMigrationSignature,
            "a migration's function is generic",
            "A migration runs a compiled function, and only the instances a program uses of a \
             generic function are compiled. Select a function with concrete types that calls it.",
        );
    }
    for &arg_ty in &fn_args {
        if !check_service_purity(
            p.modules,
            p.interfaces,
            p.signatures,
            p.abilities_arena,
            arg_ty,
            p.span,
            PurityRule::Migration,
            p.diags,
        ) {
            return QueryEntryStatus::Refused;
        }
    }
    let takes_old = fn_args.len() >= 2 && p.same(fn_args[0], old_state, 0);
    if p.failed {
        return QueryEntryStatus::Refused;
    }
    if !takes_old {
        return refuse_query(
            &mut p,
            ErrorCode::UpgradeMigrationSignature,
            "a migration's function does not take the service state first",
            "A migration's first parameter is exactly the supplied old state type.",
        );
    }
    if fn_args.len() != 2 || !p.same(fn_args[1], svc_state, 0) {
        return refuse_query(
            &mut p,
            ErrorCode::UpgradeMigrationSignature,
            "a migration must take one old state and return the new state",
            "The result must be exactly the new main service's state type.",
        );
    }
    let mut found_fn = None;
    for (i, func) in program.functions.iter().enumerate() {
        if !p.work(1) {
            return QueryEntryStatus::Refused;
        }
        if func.signature == sig_id {
            found_fn = Some(CheckedFuncId(i as u32));
        }
    }
    match found_fn {
        Some(id) => QueryEntryStatus::Accepted(id),
        None => QueryEntryStatus::Refused,
    }
}

pub fn check_statechart_view_entry(
    program: &mut CheckedProgram,
    service_idx: usize,
    name: &[u8],
    diags: &mut DiagBag,
) -> Result<CheckedFuncId, String> {
    let Some(svc_state) = program.services.get(service_idx).map(|s| s.state) else {
        return Err("selected actor index is out of range".to_string());
    };
    let mut arena_remaining = usize::MAX / 2;
    let mut p = ServiceCheck {
        modules: &program.modules,
        interfaces: &program.interfaces,
        signatures: &mut program.signatures,
        abilities_arena: &mut program.abilities,
        sig_to_func: &[],
        diags,
        arena_remaining: &mut arena_remaining,
        span: program.modules.modules[0].syntax.span,
        equal: Vec::new(),
        visible: Vec::new(),
        named: Vec::new(),
        failed: false,
    };
    if !p.work(name.len()) {
        return Err("view resolution exceeded check work limit".to_string());
    }
    let mut dot = name.len();
    while dot > 0 && name[dot - 1] != b'.' {
        dot -= 1;
    }
    let module = if dot != 0 {
        let mut found = None;
        for i in 0..p.modules.len() {
            if !p.work(dot) {
                return Err("view resolution exceeded check work limit".to_string());
            }
            if p.modules.modules[i].name.as_bytes() == &name[..dot - 1] {
                found = Some(ModuleId(i as u32));
            }
        }
        found.ok_or_else(|| "no module of that name in program for --view".to_string())?
    } else {
        ModuleId(0)
    };
    let scope = p.interfaces.scope(module);
    let Some(group_idx) = scope.find_symbol_index(&name[dot..]) else {
        return Err("no function of that name in that module for --view".to_string());
    };
    let group_sym = scope.symbol(group_idx);
    if group_sym.decl_kind != SyntaxKind::Fn {
        return Err("--view must name a function".to_string());
    }
    p.span = group_sym.name_span;
    let mut selected: Option<FuncSigId> = None;
    for i in 0..group_sym.overload_count {
        if !p.work(1) {
            return Err("view resolution exceeded check work limit".to_string());
        }
        let cand_ref = SymRef::new(module, SymIdx(group_idx.0 + i));
        let Some((cand_id, cand_sig)) = p.signatures.function_signature_by_symbol(cand_ref) else {
            continue;
        };
        let Some(cand_ty) = cand_sig.ty else {
            continue;
        };
        let (arity, arg0) = {
            let t = p.signatures.types.get(cand_ty);
            (t.arguments.len(), t.arguments.first().copied())
        };
        if arity == 2 && arg0.is_some_and(|a0| p.same(a0, svc_state, 0)) {
            selected = Some(cand_id);
        }
    }
    if p.failed {
        return Err("view function type check failed".to_string());
    }
    if selected.is_none() && group_sym.overload_count == 1 {
        selected = p
            .signatures
            .function_signature_by_symbol(SymRef::new(module, group_idx))
            .map(|(id, _)| id);
    }
    let Some(sig_id) = selected else {
        return Err("--view function must take exactly the actor state type".to_string());
    };
    let s = &p.signatures.functions[sig_id.index()];
    let fn_sym = s.function;
    let Some(fn_ty_id) = s.ty else {
        return Err("--view function has no resolved signature".to_string());
    };
    p.span = p.interfaces.symbol(fn_sym).name_span;
    let (params_mask, fn_args) = {
        let t = p.signatures.types.get(fn_ty_id);
        (t.parameters, t.arguments.clone())
    };
    if params_mask != 0 {
        return Err("--view function must not be generic".to_string());
    }
    for &arg_ty in &fn_args {
        if !check_service_purity(
            p.modules,
            p.interfaces,
            p.signatures,
            p.abilities_arena,
            arg_ty,
            p.span,
            PurityRule::Query,
            p.diags,
        ) {
            return Err("--view function must be pure (no capabilities)".to_string());
        }
    }
    if fn_args.len() != 2 || !p.same(fn_args[0], svc_state, 0) || !p.native(fn_args[1], "Text") {
        return Err("--view function must have signature fn(State) : Text".to_string());
    }
    if p.failed {
        return Err("view function type check failed".to_string());
    }
    for (i, func) in program.functions.iter().enumerate() {
        if func.signature == sig_id {
            return Ok(CheckedFuncId(i as u32));
        }
    }
    Err("compiled body for --view function was not found".to_string())
}
