use std::collections::{HashMap, HashSet};

use mo_base::{DiagBag, Diagnostic, Label, Span};
use mo_def::ErrorCode;
use mo_def::limits::{MO_LIMIT_PROGRAM_CHECK_WORK, MO_LIMIT_SOURCE_ABILITY_DEPTH};
use mo_syntax::{SyntaxKind, SyntaxTree, TokenKind};

use crate::abilities::{AbilityArena, SourceAbility, TypeArgument};
use crate::checked::{
    CheckedBody, CheckedConstant, CheckedExpression, CheckedFunction, CheckedOr, CheckedService,
    CheckedSpec, CheckedSpecKind, PurityRule,
};
use crate::ids::{CheckedFuncId, ModuleId, ProofId, SymRef, TypeId};
use crate::load::ModuleSet;
use crate::modules::ModuleInterfaces;
use crate::signatures::Signatures;
use crate::types::{SourceTypeKind, is_capability_name};

struct CapturesCtx<'a> {
    modules: &'a ModuleSet,
    interfaces: &'a ModuleInterfaces,
    signatures: &'a mut Signatures,
    abilities: &'a AbilityArena,
    functions: &'a [CheckedFunction],
    constants: &'a [CheckedConstant],
    specs: &'a [CheckedSpec],
    services: &'a [CheckedService],
    diags: &'a mut DiagBag,
    span: Span,
    free: Vec<u32>,
    spawn: Vec<u32>,
    message: Vec<u32>,
    seen: HashSet<ProofId>,
    reporting: bool,
    changed: bool,
    failed: bool,
    service: bool,
}

impl<'a> CapturesCtx<'a> {
    fn report_at(
        &mut self,
        code: ErrorCode,
        message: impl Into<String>,
        reason: Option<&'static str>,
        secondary: Option<Label>,
    ) -> bool {
        let msg = message.into();
        let mut diag = Diagnostic::new(code, self.span, msg.clone()).with_primary_text(msg);
        if let Some(r) = reason {
            diag = diag.with_reason(r);
        }
        if let Some(sec) = secondary {
            diag = diag.with_secondary(sec);
        }
        let _ = self.diags.push(diag);
        self.failed = true;
        false
    }

    fn report(
        &mut self,
        code: ErrorCode,
        message: impl Into<String>,
        reason: Option<&'static str>,
    ) -> bool {
        self.report_at(code, message, reason, None)
    }

    fn work(&mut self) -> bool {
        if self.failed {
            return false;
        }
        if self.signatures.work == MO_LIMIT_PROGRAM_CHECK_WORK {
            return self.report(
                ErrorCode::CheckProgramWork,
                "the program needs too much capability-checking work",
                None,
            );
        }
        self.signatures.work += 1;
        true
    }

    fn stored(
        &mut self,
        ty_id: TypeId,
        parameters: &mut u32,
        capability: &mut bool,
        depth: u32,
    ) -> bool {
        if !self.work() {
            return false;
        }
        if u64::from(depth) > MO_LIMIT_SOURCE_ABILITY_DEPTH {
            return self.report(
                ErrorCode::CheckAbilityDepth,
                "the type is nested too deeply",
                None,
            );
        }
        let ty = self.signatures.types.get(ty_id);
        match ty.kind {
            SourceTypeKind::Function => {
                *capability = *capability || self.service;
                return true;
            }
            SourceTypeKind::Parameter => {
                if let Some(slot) = ty.param_slot() {
                    *parameters |= 1u32 << slot;
                }
                return true;
            }
            SourceTypeKind::Named => {
                if let Some(owner_sym) = ty.owner.as_source() {
                    let Some((_, owner)) = self.signatures.nominal_signature_by_symbol(owner_sym)
                    else {
                        return true;
                    };
                    *capability = *capability
                        || owner.holds_capability
                        || (self.service && owner.holds_function);
                    let capture_params = owner.capture_parameters;
                    let owner_ty = owner.ty;
                    let arg_count = ty.arguments.len();
                    for i in 0..arg_count {
                        let owner_param_mask = self
                            .signatures
                            .types
                            .get(self.signatures.types.get(owner_ty).arguments[i])
                            .parameters;
                        let arg_ty = self.signatures.types.get(ty_id).arguments[i];
                        if (capture_params & owner_param_mask) != 0
                            && !self.stored(arg_ty, parameters, capability, depth + 1)
                        {
                            return false;
                        }
                    }
                    return true;
                }
                if ty.module.is_none() && is_capability_name(&ty.name) {
                    *capability = true;
                }
            }
            SourceTypeKind::Tuple => {}
        }
        let arg_count = self.signatures.types.get(ty_id).arguments.len();
        for i in 0..arg_count {
            let arg_ty = self.signatures.types.get(ty_id).arguments[i];
            if !self.stored(arg_ty, parameters, capability, depth + 1) {
                return false;
            }
        }
        true
    }

    fn check_use(
        &mut self,
        caller: Option<CheckedFuncId>,
        symbol: Option<SymRef>,
        arguments: &[TypeArgument],
    ) -> bool {
        let Some(sym_ref) = symbol else {
            return true;
        };
        if self.interfaces.symbol(sym_ref).decl_kind != SyntaxKind::Fn || arguments.is_empty() {
            return true;
        }
        let mut lo = 0usize;
        let mut hi = self.signatures.functions.len();
        while lo < hi {
            if !self.work() {
                return false;
            }
            let mid = lo + (hi - lo) / 2;
            if self.signatures.functions[mid].function < sym_ref {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        debug_assert!(
            lo < self.signatures.functions.len()
                && self.signatures.functions[lo].function == sym_ref
        );
        let target_sig = crate::ids::FuncSigId(lo as u32);
        let callee = self
            .functions
            .iter()
            .position(|f| f.signature == target_sig);
        let Some(callee_idx) = callee else {
            return true;
        };
        let required = self.free[callee_idx] | self.spawn[callee_idx] | self.message[callee_idx];
        if required == 0 {
            return true;
        }
        for arg in arguments {
            let Some(slot) = self.signatures.types.get(arg.parameter).param_slot() else {
                continue;
            };
            let bit = 1u32 << slot;
            if required & bit == 0 {
                continue;
            }
            let mut parameters = 0u32;
            let mut capability = false;
            if !self.stored(arg.ty, &mut parameters, &mut capability, 0) {
                return false;
            }
            let spawn = self.spawn[callee_idx] & bit != 0;
            let message = self.message[callee_idx] & bit != 0;
            if spawn || message {
                let transfer = self.signatures.transfer(arg.ty);
                if self.reporting
                    && ((spawn && transfer.single_owner) || (message && transfer.unsafe_message))
                {
                    return self.report(ErrorCode::CapabilityCapture,
                        if message && transfer.unsafe_message { "a type argument is unsafe in a process message" } else { "a type argument captures a single-owner handle across spawn" },
                        Some("Process transfer restrictions apply through generic calls (reference 11.4)."));
                }
                if let Some(id) = caller {
                    for (applies, mask) in [
                        (spawn, &mut self.spawn[id.index()]),
                        (message, &mut self.message[id.index()]),
                    ] {
                        if applies && parameters & !*mask != 0 {
                            *mask |= parameters;
                            self.changed = true;
                        }
                    }
                }
            }
            if self.free[callee_idx] & bit == 0 {
                continue;
            }
            if capability {
                if self.reporting {
                    let sym = self.interfaces.symbol(sym_ref);
                    let truncated = truncate_utf8(&sym.name, 128);
                    let message =
                        format!("{truncated} makes an anonymous function capture a capability");
                    let label = Label::with_text(sym.declaration_span, "captures its parameter");
                    return self.report_at(
                        ErrorCode::CapabilityCapture,
                        message,
                        Some(
                            "This generic function's anonymous functions capture a value of \
                             this type argument, and anonymous functions can't capture \
                             capabilities, or values holding them (reference 11.4).",
                        ),
                        Some(label),
                    );
                }
                continue;
            }
            if parameters != 0
                && let Some(caller_id) = caller
            {
                let own_reqs = &self.signatures.functions
                    [self.functions[caller_id.index()].signature.index()]
                .requirements;
                for (j, req) in own_reqs.iter().enumerate() {
                    if (parameters & (1u32 << j)) != 0
                        && !req.has_builtin(SourceAbility::Number)
                        && (self.free[caller_id.index()] & (1u32 << j)) == 0
                    {
                        self.free[caller_id.index()] |= 1u32 << j;
                        self.changed = true;
                    }
                }
            }
        }
        true
    }

    fn check_proof(
        &mut self,
        caller: Option<CheckedFuncId>,
        proof_id: ProofId,
        depth: u32,
    ) -> bool {
        if !self.work() {
            return false;
        }
        if u64::from(depth) > MO_LIMIT_SOURCE_ABILITY_DEPTH {
            return self.report(
                ErrorCode::CheckAbilityDepth,
                "the ability dependency path is too deep",
                None,
            );
        }
        if !self.seen.insert(proof_id) {
            return true;
        }
        let proof = self.abilities.get(proof_id);
        if !self.check_use(caller, proof.function, &proof.arguments)
            || !self.check_use(caller, proof.encode_function, &proof.encode_arguments)
            || !self.check_use(caller, proof.decode_function, &proof.decode_arguments)
        {
            return false;
        }
        for um in &proof.user_methods {
            if !self.check_use(caller, Some(um.function), &um.arguments) {
                return false;
            }
        }
        for &part in &proof.parts {
            if !self.check_proof(caller, part, depth + 1) {
                return false;
            }
        }
        for &part in &proof.encode_parts {
            if !self.check_proof(caller, part, depth + 1) {
                return false;
            }
        }
        for &part in &proof.decode_parts {
            if !self.check_proof(caller, part, depth + 1) {
                return false;
            }
        }
        for um in &proof.user_methods {
            for &part in &um.parts {
                if !self.check_proof(caller, part, depth + 1) {
                    return false;
                }
            }
        }
        true
    }

    fn check_body(
        &mut self,
        module: ModuleId,
        caller: Option<CheckedFuncId>,
        body: &CheckedBody,
    ) -> bool {
        self.seen.clear();
        let tree = &self.modules.module(module).syntax.tree;
        for row in &body.items {
            self.span = tree.node(row.syntax).span;
            if !self.work() || !self.check_use(caller, row.symbol, &row.arguments) {
                return false;
            }
            for ab in &row.abilities {
                if !self.check_proof(caller, ab.implementation, 0) {
                    return false;
                }
            }
        }
        true
    }

    fn sweep(&mut self) -> bool {
        for i in 0..self.functions.len() {
            let func_id = CheckedFuncId(i as u32);
            let module = self.interfaces.symbol(self.functions[i].symbol).module;
            if !self.check_body(module, Some(func_id), &self.functions[i].body) {
                return false;
            }
        }
        for i in 0..self.specs.len() {
            let spec = &self.specs[i];
            if spec.subject.is_none() && self.functions.is_empty() {
                continue;
            }
            let caller = spec.subject.or(Some(CheckedFuncId(0)));
            if !self.check_body(spec.module, caller, &spec.body) {
                return false;
            }
            if spec.kind == CheckedSpecKind::Anchor
                && let Some(subj_id) = spec.subject
            {
                let tree = &self.modules.module(spec.module).syntax.tree;
                self.span = tree.node(spec.syntax).span;
                let sym = self.functions[subj_id.index()].symbol;
                if !self.check_use(caller, Some(sym), &spec.arguments) {
                    return false;
                }
            }
        }
        for i in 0..self.constants.len() {
            let module = self.interfaces.symbol(self.constants[i].symbol).module;
            let caller = if self.functions.is_empty() {
                None
            } else {
                Some(CheckedFuncId(0))
            };
            if !self.check_body(module, caller, &self.constants[i].initializer) {
                return false;
            }
        }
        for i in 0..self.services.len() {
            let service = &self.services[i];
            let caller = if self.functions.is_empty() {
                None
            } else {
                Some(CheckedFuncId(0))
            };
            if !self.check_body(service.module, caller, &service.initializer) {
                return false;
            }
            for timer in &service.timers {
                if !self.check_body(service.module, caller, &timer.interval) {
                    return false;
                }
            }
            for promise in &service.promises {
                if !self.check_body(service.module, caller, &promise.spec.body) {
                    return false;
                }
                for anchor in &promise.anchors {
                    if !self.check_body(service.module, caller, &anchor.body) {
                        return false;
                    }
                }
            }
        }
        true
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn is_direct_fn_call(p: &CheckedExpression, interfaces: &ModuleInterfaces) -> bool {
    p.operation == TokenKind::Eof
        && p.lambda.is_none()
        && p.match_info.is_none()
        && p.try_info.is_none()
        && p.or_kind == CheckedOr::Absent
        && p.field.is_none()
        && p.service.is_none()
        && !p.assignment
        && p.user_ability.is_none()
        && (p
            .symbol
            .is_some_and(|s| interfaces.symbol(s).decl_kind == SyntaxKind::Fn)
            || p.native.as_deref().is_some_and(|n| n.contains('.')))
}

fn is_indirect_fn_call(p: &CheckedExpression, tree: &SyntaxTree) -> bool {
    p.operation == TokenKind::Eof
        && p.symbol.is_none()
        && p.native.is_none()
        && p.user_ability.is_none()
        && p.field.is_none()
        && p.service.is_none()
        && p.lambda.is_none()
        && p.match_info.is_none()
        && p.try_info.is_none()
        && p.or_kind == CheckedOr::Absent
        && !p.assignment
        && matches!(
            tree.node(p.syntax).kind,
            SyntaxKind::Call | SyntaxKind::Postfix
        )
}

fn is_callee_param_non_escaping(
    callee_symbol: Option<SymRef>,
    callee_native: Option<&str>,
    param_index: u32,
    non_escaping: &[u32],
    sym_to_func: &HashMap<SymRef, usize>,
    signatures: &Signatures,
) -> bool {
    if param_index >= 32 {
        return false;
    }
    if let Some(sym) = callee_symbol {
        return sym_to_func
            .get(&sym)
            .is_some_and(|&fidx| (non_escaping[fidx] & (1u32 << param_index)) != 0);
    }
    if let Some(nat) = callee_native {
        return signatures
            .native
            .iter()
            .find(|n| n.qualified == nat)
            .is_some_and(|n| (n.non_escaping_params & (1u32 << param_index)) != 0);
    }
    false
}

fn build_body_parents(body: &CheckedBody) -> Vec<Option<(usize, usize)>> {
    let mut parents = vec![None; body.items.len()];
    for (pid, row) in body.items.iter().enumerate() {
        for (slot, &op_id) in row.operands.iter().enumerate() {
            parents[op_id.index()] = Some((pid, slot));
        }
    }
    parents
}

type BodyParents = Vec<Option<(usize, usize)>>;

struct SubjectSpec {
    spec_idx: usize,
    parents: BodyParents,
}

struct NonEscapingEnv<'a> {
    interfaces: &'a ModuleInterfaces,
    signatures: &'a Signatures,
    non_escaping: &'a [u32],
    sym_to_func: &'a HashMap<SymRef, usize>,
}

fn binding_non_escaping_in_body(
    env: &NonEscapingEnv<'_>,
    tree: &SyntaxTree,
    body: &CheckedBody,
    parents: &[Option<(usize, usize)>],
    bid: crate::ids::CheckedBindingId,
) -> bool {
    for (r_idx, row) in body.items.iter().enumerate() {
        if row.binding != Some(bid) || !row.operands.is_empty() {
            continue;
        }
        let mut cur = r_idx;
        let use_ok = loop {
            let Some((p_idx, slot)) = parents[cur] else {
                break false;
            };
            let p = &body.items[p_idx];
            if tree.node(p.syntax).kind == SyntaxKind::Group {
                cur = p_idx;
                continue;
            }
            if is_indirect_fn_call(p, tree) && slot == 0 {
                break true;
            }
            if is_direct_fn_call(p, env.interfaces) {
                let param_idx = if p.receiver.is_some() && p.operands.first().copied() == p.receiver
                {
                    Some(slot as u32)
                } else if slot >= 1 {
                    Some((slot - 1) as u32)
                } else {
                    None
                };
                if let Some(pi) = param_idx {
                    break is_callee_param_non_escaping(
                        p.symbol,
                        p.native.as_deref(),
                        pi,
                        env.non_escaping,
                        env.sym_to_func,
                        env.signatures,
                    );
                }
            }
            break false;
        };
        if !use_ok {
            return false;
        }
    }
    for lam in &body.lambdas {
        if !lam.captures.contains(&bid) {
            continue;
        }
        let lam_ok = lam.scoped_call.as_ref().is_some_and(|sc| {
            is_callee_param_non_escaping(
                sc.callee_symbol,
                sc.callee_native.as_deref(),
                sc.param_index,
                env.non_escaping,
                env.sym_to_func,
                env.signatures,
            )
        });
        if !lam_ok {
            return false;
        }
    }
    true
}

fn compute_non_escaping_params(
    modules: &ModuleSet,
    interfaces: &ModuleInterfaces,
    signatures: &Signatures,
    functions: &[CheckedFunction],
    specs: &[CheckedSpec],
) -> (Vec<u32>, HashMap<SymRef, usize>) {
    let mut sym_to_func = HashMap::with_capacity(functions.len());
    let mut non_escaping = vec![0u32; functions.len()];
    let mut fn_parents: Vec<BodyParents> = Vec::with_capacity(functions.len());
    let mut subject_specs: Vec<Vec<SubjectSpec>> =
        (0..functions.len()).map(|_| Vec::new()).collect();

    for (i, func) in functions.iter().enumerate() {
        sym_to_func.insert(func.symbol, i);
        let body = &func.body;
        let mut mask = 0u32;
        for (k, &bid) in func.parameters.iter().take(32).enumerate() {
            let pty = body.binding(bid).ty;
            if signatures.types.get(pty).kind == SourceTypeKind::Function {
                mask |= 1u32 << k;
            }
        }
        non_escaping[i] = mask;
        fn_parents.push(if mask == 0 {
            Vec::new()
        } else {
            build_body_parents(body)
        });
    }

    for (s_idx, spec) in specs.iter().enumerate() {
        if let Some(subj) = spec.subject
            && non_escaping[subj.index()] != 0
            && !spec.parameters.is_empty()
        {
            subject_specs[subj.index()].push(SubjectSpec {
                spec_idx: s_idx,
                parents: build_body_parents(&spec.body),
            });
        }
    }

    loop {
        let mut changed = false;
        for (i, func) in functions.iter().enumerate() {
            let mut mask = non_escaping[i];
            if mask == 0 {
                continue;
            }
            let tree = &modules
                .module(interfaces.symbol(func.symbol).module)
                .syntax
                .tree;
            for (k, &bid) in func.parameters.iter().take(32).enumerate() {
                if (mask & (1u32 << k)) == 0 {
                    continue;
                }
                let env = NonEscapingEnv {
                    interfaces,
                    signatures,
                    non_escaping: &non_escaping,
                    sym_to_func: &sym_to_func,
                };
                let mut safe =
                    binding_non_escaping_in_body(&env, tree, &func.body, &fn_parents[i], bid);
                if safe {
                    for sp in &subject_specs[i] {
                        let spec = &specs[sp.spec_idx];
                        if let Some(&s_bid) = spec.parameters.get(k) {
                            let stree = &modules.module(spec.module).syntax.tree;
                            if !binding_non_escaping_in_body(
                                &env,
                                stree,
                                &spec.body,
                                &sp.parents,
                                s_bid,
                            ) {
                                safe = false;
                                break;
                            }
                        }
                    }
                }
                if !safe {
                    mask &= !(1u32 << k);
                    changed = true;
                }
            }
            non_escaping[i] = mask;
        }
        if !changed {
            break;
        }
    }

    (non_escaping, sym_to_func)
}

fn check_body_scoped_captures(
    body: &CheckedBody,
    non_escaping: &[u32],
    sym_to_func: &HashMap<SymRef, usize>,
    signatures: &Signatures,
    diags: &mut DiagBag,
    any_error: &mut bool,
) -> u32 {
    let mut escaping_generic = 0u32;
    for lam in &body.lambdas {
        if lam.scoped_call.as_ref().is_some_and(|call| call.task) {
            continue;
        }

        let non_escaping_ok = lam.scoped_call.as_ref().is_some_and(|sc| {
            is_callee_param_non_escaping(
                sc.callee_symbol,
                sc.callee_native.as_deref(),
                sc.param_index,
                non_escaping,
                sym_to_func,
                signatures,
            )
        });
        if non_escaping_ok {
            continue;
        }
        escaping_generic |= lam.generic_captures;
        for cap in &lam.cap_captures {
            *any_error = true;
            let diag = Diagnostic::new(
                ErrorCode::CapabilityCapture,
                cap.use_span,
                "an anonymous function can't capture a capability",
            )
            .with_primary_text("pass capabilities as parameters instead")
            .with_reason(
                "Anonymous functions can't capture capabilities, or values holding them \
                 (reference 11.4).",
            )
            .with_secondary(Label::with_text(cap.decl_span, "declared here"));
            let _ = diags.push(diag);
        }
    }
    escaping_generic
}

#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "capture analysis mirrors C mo_check_captures and threads shared checker state"
)]
pub fn check_capture_arguments(
    modules: &ModuleSet,
    interfaces: &ModuleInterfaces,
    signatures: &mut Signatures,
    abilities: &AbilityArena,
    functions: &[CheckedFunction],
    constants: &[CheckedConstant],
    specs: &[CheckedSpec],
    services: &[CheckedService],
    diags: &mut DiagBag,
) -> bool {
    let (non_escaping, sym_to_func) = if functions.is_empty() {
        (Vec::new(), HashMap::new())
    } else {
        compute_non_escaping_params(modules, interfaces, signatures, functions, specs)
    };

    let mut any_cap_error = false;
    let mut free = vec![0u32; functions.len()];
    let mut spawn = vec![0; functions.len()];
    let mut message = vec![0; functions.len()];
    let mut transfers = HashMap::new();
    let mut any = 0u32;
    for (i, func) in functions.iter().enumerate() {
        let esc = check_body_scoped_captures(
            &func.body,
            &non_escaping,
            &sym_to_func,
            signatures,
            diags,
            &mut any_cap_error,
        );
        free[i] = func.body.capture_free_parameters | esc;
        for lam in &func.body.lambdas {
            if let Some(call) = &lam.scoped_call
                && call.task
            {
                spawn[i] |= lam.generic_captures;
            }
        }
        for item in &func.body.items {
            message[i] |= signatures
                .transfer_cached(item.ty, &mut transfers)
                .payload_parameters;
        }
        any |= free[i] | spawn[i] | message[i];
    }
    for spec in specs {
        let esc = check_body_scoped_captures(
            &spec.body,
            &non_escaping,
            &sym_to_func,
            signatures,
            diags,
            &mut any_cap_error,
        );
        if let Some(subj) = spec.subject {
            let idx = subj.index();
            let combined = spec.body.capture_free_parameters | esc;
            free[idx] |= combined;
            for lam in &spec.body.lambdas {
                if let Some(call) = &lam.scoped_call
                    && call.task
                {
                    spawn[idx] |= lam.generic_captures;
                }
            }
            for item in &spec.body.items {
                message[idx] |= signatures
                    .transfer_cached(item.ty, &mut transfers)
                    .payload_parameters;
            }
            any |= combined | spawn[idx] | message[idx];
        }
    }
    for c in constants {
        let _ = check_body_scoped_captures(
            &c.initializer,
            &non_escaping,
            &sym_to_func,
            signatures,
            diags,
            &mut any_cap_error,
        );
    }
    for svc in services {
        let _ = check_body_scoped_captures(
            &svc.initializer,
            &non_escaping,
            &sym_to_func,
            signatures,
            diags,
            &mut any_cap_error,
        );
        for timer in &svc.timers {
            let _ = check_body_scoped_captures(
                &timer.interval,
                &non_escaping,
                &sym_to_func,
                signatures,
                diags,
                &mut any_cap_error,
            );
        }
        for promise in &svc.promises {
            let _ = check_body_scoped_captures(
                &promise.spec.body,
                &non_escaping,
                &sym_to_func,
                signatures,
                diags,
                &mut any_cap_error,
            );
            for anchor in &promise.anchors {
                let _ = check_body_scoped_captures(
                    &anchor.body,
                    &non_escaping,
                    &sym_to_func,
                    signatures,
                    diags,
                    &mut any_cap_error,
                );
            }
        }
    }
    if any_cap_error {
        diags.sort();
        return false;
    }
    if any == 0 || functions.is_empty() {
        return true;
    }
    let mut ctx = CapturesCtx {
        modules,
        interfaces,
        signatures,
        abilities,
        functions,
        constants,
        specs,
        services,
        diags,
        span: modules.module(ModuleId(0)).syntax.span,
        free,
        spawn,
        message,
        seen: HashSet::new(),
        reporting: false,
        changed: false,
        failed: false,
        service: false,
    };
    loop {
        ctx.changed = false;
        if !ctx.sweep() {
            return false;
        }
        if !ctx.changed {
            break;
        }
    }
    ctx.reporting = true;
    ctx.sweep()
}

#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "service purity check mirrors C check_service_purity and threads shared checker state"
)]
pub fn check_service_purity(
    modules: &ModuleSet,
    interfaces: &ModuleInterfaces,
    signatures: &mut Signatures,
    abilities: &AbilityArena,
    ty_id: TypeId,
    span: Span,
    rule: PurityRule,
    diags: &mut DiagBag,
) -> bool {
    let mut ctx = CapturesCtx {
        modules,
        interfaces,
        signatures,
        abilities,
        functions: &[],
        constants: &[],
        specs: &[],
        services: &[],
        diags,
        span,
        free: Vec::new(),
        spawn: Vec::new(),
        message: Vec::new(),
        seen: HashSet::new(),
        reporting: false,
        changed: false,
        failed: false,
        service: true,
    };
    let mut parameters = 0u32;
    let mut capability = false;
    if !ctx.stored(ty_id, &mut parameters, &mut capability, 0) {
        return false;
    }
    debug_assert_eq!(parameters, 0);
    if !capability {
        return true;
    }
    match rule {
        PurityRule::Migration => ctx.report(
            ErrorCode::UpgradeMigrationSignature,
            "a migration value holds a capability or function",
            Some(
                "A migration's old state and new result must be pure, including every nested type.",
            ),
        ),
        PurityRule::Query => ctx.report(
            ErrorCode::QueryCapability,
            "a query value holds a capability or function",
            Some(
                "A query's parameters and result cannot contain capabilities or functions, \
                 even inside records, choices, tuples or collections.",
            ),
        ),
        PurityRule::Service => ctx.report(
            ErrorCode::ServiceCapability,
            "a service value holds a capability or function",
            Some(
                "Service state, tool inputs and tool results cannot contain capabilities or \
                 functions (reference 11.5).",
            ),
        ),
    }
}
