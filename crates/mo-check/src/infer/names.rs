use mo_base::{Edit, Fix, Span};
use mo_def::ErrorCode;
use mo_def::limits::{MO_LIMIT_FIELDS, MO_LIMIT_TYPE_PARAMETERS};
use mo_syntax::{NodeId, SyntaxKind};

use crate::abilities::ParamConstraints;

use crate::ids::{DataSigId, ModuleId, NativeSigId, SymIdx, SymRef, TypeId};
use crate::modules::{ModuleScope, is_source_builtin};
use crate::types::{SourceTypeKind, TypeOwner, builtin_case_by_name_for_type, builtin_type_arity};

use super::{
    Capture, CapturePath, CapturePathId, CaptureWrite, CaptureWriteId, Dispatch, DispatchId,
    InferState, InferValue, Local, LocalId, NameRef, NameSlot, NoteId, NoteRange, SIZEOF_DISPATCH,
    SIZEOF_LOCAL, SIZEOF_NAME_SLOT, SIZEOF_PTR, TermId, UNKNOWN_MEMBER_MSG,
};

impl<'a> InferState<'a> {
    pub(crate) fn enclosing_parameter_by_name(&self, name: &[u8]) -> Option<TypeId> {
        self.enclosing
            .type_parameters
            .iter()
            .copied()
            .find(|&tp| self.signatures.types.get(tp).name.as_bytes() == name)
    }

    pub(crate) fn filesystem_case_hint(&self, name: NodeId) -> Option<String> {
        let case = crate::types::BUILTIN_CASES.iter().find(|case| {
            matches!(case.ty, "EntryKind" | "FileError")
                && case.name.as_bytes() == self.node_text(name)
        })?;
        Some(format!(
            "Use {}.{} for the filesystem case (reference 10.5).",
            case.ty, case.name
        ))
    }

    pub(crate) fn length_habit(&self, name: NodeId) -> Option<&'static str> {
        let text = self.node_text(name);
        if text == b"len" || text == b"length" {
            Some(
                "The library has no len or length: a list's length is list.size, and a text's \
                 is text.char_count or text.byte_count (reference 3.4).",
            )
        } else {
            None
        }
    }

    pub(crate) fn ensure_slot(&mut self, key: &[u8]) -> bool {
        if self.names.contains_key(key) {
            return true;
        }
        if !self.charge_arena(1, SIZEOF_NAME_SLOT) {
            return false;
        }
        self.names.insert(
            key.to_vec(),
            NameSlot {
                module_use: None,
                local_name: None,
                active: None,
                expired: None,
            },
        );
        true
    }

    fn record_binding(&mut self, name: NameRef, ty: TermId, variable: bool) -> bool {
        let v = InferValue {
            ty: Some(ty),
            binding: Some(name),
            ..InferValue::default()
        };
        let ok = match name {
            NameRef::Syntax(nid) => self.record_syntax(nid, v),
            NameRef::Synthetic { name: text, span } => self.record_synthetic(text, span, v),
        };
        if !ok {
            return false;
        }
        if self.checked && !name.is_underscore(self.tree()) {
            let last = self.notes_tail;
            if let Some(lid) = last {
                self.notes[lid.index()].binding = Some(lid);
                self.notes[lid.index()].variable = variable;
                self.binding_count += 1;
            }
        }
        true
    }

    pub(crate) fn bind(&mut self, name: NameRef, ty: TermId, variable: bool) -> bool {
        let tree = self.tree();
        if name.is_underscore(tree) {
            return self.record_binding(name, ty, variable);
        }
        let key = name.bytes(tree).to_vec();
        let name_span = name.span(tree);
        if !self.ensure_slot(&key) {
            return false;
        }
        if let Some(slot) = self.names.get(&key) {
            if let Some(active_id) = slot.active {
                let prev_span = self.locals[active_id.index()].name.span(self.tree());
                return self.problem(
                    ErrorCode::BindRepeated,
                    name_span,
                    "a visible name is bound again",
                    Some(
                        "While a local name or parameter is visible it can't be bound again, \
                         even in an inner block (reference 6.1).",
                    ),
                    Some(prev_span),
                );
            }
            if let Some(mod_span) = slot.module_use {
                return self.problem(
                    ErrorCode::BindRepeated,
                    name_span,
                    "a name means both a local and a module function",
                    Some(
                        "A function can't refer to its module's function by a name it uses for \
                         a local (reference 6.1).",
                    ),
                    Some(mod_span),
                );
            }
        }
        if !self.charge_arena(1, SIZEOF_LOCAL) {
            return false;
        }
        let local_id = LocalId(self.locals.len() as u32);
        self.locals.push(Local {
            name_key: key.clone(),
            name,
            ty,
            previous: self.active_locals_head,
            binding: None,
            writes: None,
            function: self.lambda_depth,
            version: 0,
            pattern_group: 0,
            pattern_alternative: 0,
            variable,
            used: false,
            statement: false,
        });
        if let Some(slot) = self.names.get_mut(&key) {
            slot.local_name = Some(name_span);
            slot.active = Some(local_id);
        }
        self.active_locals_head = Some(local_id);
        if !self.record_binding(name, ty, variable) {
            return false;
        }
        self.locals[local_id.index()].binding = self.notes_tail;
        true
    }

    pub(crate) fn leave(&mut self, mark: Option<LocalId>) -> bool {
        while self.active_locals_head != mark {
            let Some(lid) = self.active_locals_head else {
                break;
            };
            let (used, starts_underscore, span, key, prev) = {
                let l = &self.locals[lid.index()];
                (
                    l.used,
                    l.name_key.first() == Some(&b'_'),
                    l.name.span(self.tree()),
                    l.name_key.clone(),
                    l.previous,
                )
            };
            if !used && !starts_underscore {
                self.unused = Some(lid);
                self.defer(
                    ErrorCode::UnusedName,
                    span,
                    "a name or parameter is unused",
                    Some("A name starting with _ is unused on purpose (reference 6.1)."),
                );
            }
            if let Some(slot) = self.names.get_mut(&key) {
                slot.active = None;
                slot.expired = Some(lid);
            }
            self.active_locals_head = prev;
        }
        true
    }

    fn capture_local(&mut self, local_id: LocalId, use_span: Span) -> bool {
        let local_fn = self.locals[local_id.index()].function;
        let mut cur = self.lambda_frame;
        while let Some(lam_id) = cur {
            let depth = self.lambdas[lam_id.index()].depth;
            if local_fn >= depth {
                break;
            }
            if !self.work() {
                return false;
            }
            let cap_len = self.lambdas[lam_id.index()].captures.len();
            let mut existing_pos = None;
            for i in 0..cap_len {
                if !self.work() {
                    return false;
                }
                if self.lambdas[lam_id.index()].captures[i].local == local_id {
                    existing_pos = Some(i);
                    break;
                }
            }
            if let Some(pos) = existing_pos {
                if self.lambdas[lam_id.index()].captures[pos].use_span.start <= use_span.start {
                    cur = self.lambdas[lam_id.index()].parent;
                    continue;
                }
                self.lambdas[lam_id.index()].captures.remove(pos);
            } else {
                if (self.lambdas[lam_id.index()].captures.len() as u64) == MO_LIMIT_FIELDS {
                    return self.problem(
                        ErrorCode::TooManyFields,
                        use_span,
                        "an anonymous function captures too many values",
                        None,
                        None,
                    );
                }
                if !self.charge_arena(1, 24) {
                    return false;
                }
            }
            let cur_len = self.lambdas[lam_id.index()].captures.len();
            let mut insert_at = 0usize;
            while insert_at < cur_len
                && self.lambdas[lam_id.index()].captures[insert_at]
                    .use_span
                    .start
                    < use_span.start
            {
                if !self.work() {
                    return false;
                }
                insert_at += 1;
            }
            self.lambdas[lam_id.index()].captures.insert(
                insert_at,
                Capture {
                    local: local_id,
                    use_span,
                },
            );
            cur = self.lambdas[lam_id.index()].parent;
        }
        true
    }

    pub(crate) fn capture_write(
        &mut self,
        local_id: LocalId,
        syntax: NodeId,
        target: NodeId,
    ) -> bool {
        if !self.checked {
            return true;
        }
        if !self.charge_arena(1, 32) {
            return false;
        }
        let wid = CaptureWriteId(self.capture_writes.len() as u32);
        let next = self.locals[local_id.index()].writes;
        self.capture_writes.push(CaptureWrite {
            syntax,
            target,
            path: self.capture_path,
            next,
        });
        self.locals[local_id.index()].writes = Some(wid);
        true
    }

    pub(crate) fn push_capture_path(&mut self, group: NodeId, arm: u32) -> bool {
        if !self.checked {
            return true;
        }
        if !self.charge_arena(1, 24) {
            return false;
        }
        let pid = CapturePathId(self.capture_paths.len() as u32);
        self.capture_paths.push(CapturePath {
            group,
            arm,
            parent: self.capture_path,
        });
        self.capture_path = Some(pid);
        true
    }

    pub(crate) fn find_symbol_in(&self, module: ModuleId, name: NodeId) -> Option<(SymRef, u32)> {
        let scope = self.interfaces.scope(module);
        let idx = scope.find_symbol_index(self.node_text(name))?;
        let sym = scope.symbol(idx);
        Some((SymRef::new(module, idx), sym.overload_count))
    }

    pub(crate) fn data_type(&mut self, symbol: SymRef) -> Option<DataSigId> {
        let sym = self.interfaces.symbol(symbol);
        if self.signatures.recovering
            && matches!(
                sym.decl_kind,
                SyntaxKind::Struct | SyntaxKind::CaseDecl | SyntaxKind::Enum
            )
        {
            let owner = match sym.owner {
                Some(o) => SymRef::new(sym.module, o),
                None => symbol,
            };
            let invalid = self
                .signatures
                .nominal_signature_by_symbol(owner)
                .is_none_or(|(_, n)| n.invalid);
            if invalid {
                self.failed = true;
                self.fatal = true;
                self.unavailable = true;
                return None;
            }
        }
        self.signatures
            .data_signature_by_symbol(symbol)
            .map(|(id, _)| id)
    }

    pub(crate) fn visible_data(&mut self, owner: SymRef) -> bool {
        let sym = self.interfaces.symbol(owner);
        if sym.module == self.enclosing.module {
            return true;
        }
        if !sym.insides {
            return self.problem(
                ErrorCode::DataPrivate,
                self.span,
                "the type's fields or cases are hidden",
                Some(
                    "Outside its module a type exposed without (..) can't be built, taken apart \
                     or have its fields read (reference 10.2).",
                ),
                Some(sym.name_span),
            );
        }
        true
    }

    fn find_alias_idx(&self, scope: &ModuleScope, prefix: NodeId) -> Option<usize> {
        let target = self.node_text(prefix);
        let mut lo = 0usize;
        let mut hi = scope.aliases.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if scope.aliases[mid].name.as_bytes() < target {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo < scope.aliases.len() && scope.aliases[lo].name.as_bytes() == target {
            Some(lo)
        } else {
            None
        }
    }

    pub(crate) fn expected_builtin_type_name(
        &mut self,
        expected: Option<TermId>,
    ) -> Option<String> {
        let tid = self.root(expected?);
        let shape = &self.terms[tid.index()].shape;
        (shape.kind == SourceTypeKind::Named && shape.module.is_none()).then(|| shape.name.clone())
    }

    pub(crate) fn resolve_builtin_case(
        &mut self,
        name: NodeId,
        prefix: Option<NodeId>,
    ) -> Option<&'static crate::types::BuiltinCase> {
        self.resolve_builtin_case_for_type(name, prefix, None)
    }

    pub(crate) fn resolve_builtin_case_for_type(
        &mut self,
        name: NodeId,
        prefix: Option<NodeId>,
        expected: Option<TermId>,
    ) -> Option<&'static crate::types::BuiltinCase> {
        let expected_ty = self.expected_builtin_type_name(expected);
        let exp = expected_ty.as_deref();
        let name_bytes = self.node_text(name);
        if prefix.is_none() {
            let own_lib = {
                let scope = self.interfaces.scope(self.enclosing.module);
                scope.library.then(|| scope.name.clone()).flatten()
            };
            if let Some(lib_name) = own_lib
                && let Some(case) =
                    builtin_case_by_name_for_type(name_bytes, Some(lib_name.as_bytes()), exp)
            {
                return Some(case);
            }
            let imported_match = {
                let scope = self.interfaces.scope(self.enclosing.module);
                scope.imported_builtins.iter().find_map(|ib| {
                    if !ib.insides {
                        return None;
                    }
                    let case =
                        builtin_case_by_name_for_type(name_bytes, Some(ib.module.as_bytes()), exp)?;
                    (case.ty == ib.full_name).then_some((case, ib.origin, ib.origin_span))
                })
            };
            if let Some((case, origin, origin_span)) = imported_match {
                if self
                    .signatures
                    .use_import(self.enclosing.module, origin, origin_span)
                {
                    return Some(case);
                }
                let span = self.node(name).span;
                let _ = self.problem(
                    ErrorCode::CheckProgramWork,
                    span,
                    "the program needs too much import-checking work",
                    None,
                    None,
                );
                return None;
            }
            return builtin_case_by_name_for_type(name_bytes, None, exp);
        }
        let scope = self.interfaces.scope(self.enclosing.module);
        let caller_library = scope.library;
        let alias = prefix.and_then(|p| self.find_alias_idx(scope, p));
        let module = if let Some(i) = alias {
            let target = self.interfaces.scope(scope.aliases[i].module);
            if !target.library {
                return None;
            }
            Some(target.name.as_deref()?.as_bytes())
        } else if let Some(p) = prefix {
            let p_bytes = self.node_text(p);
            if matches!(p_bytes, b"HttpServer" | b"Command")
                && !(scope.library && scope.name.as_deref().map(str::as_bytes) == Some(p_bytes))
            {
                return None;
            }
            Some(p_bytes)
        } else {
            None
        };
        let case = builtin_case_by_name_for_type(name_bytes, module, exp)?;
        if !caller_library
            && let Some(spec) = mo_def::stdlib_types::StdlibTypeId::by_full_name(case.ty)
            && crate::modules::is_private_stdlib_type(spec)
        {
            return None;
        }
        self.use_alias(alias, name).then_some(case)
    }

    pub(crate) fn prefix_module(&mut self, prefix: NodeId) -> (Option<ModuleId>, Option<usize>) {
        let scope = self.interfaces.scope(self.enclosing.module);
        if let Some(idx) = self.find_alias_idx(scope, prefix) {
            return (Some(scope.aliases[idx].module), Some(idx));
        }
        let prefix_bytes = self.node_text(prefix);
        let implicit = is_source_builtin(prefix_bytes)
            || (scope.library && scope.name.as_deref().map(str::as_bytes) == Some(prefix_bytes));
        if implicit {
            for i in 0..self.interfaces.len() {
                if !self.work() {
                    return (None, None);
                }
                let mid = ModuleId(i as u32);
                let lib = self.interfaces.scope(mid);
                if lib.library && lib.name.as_deref().map(str::as_bytes) == Some(prefix_bytes) {
                    return (Some(mid), None);
                }
            }
        }
        (None, None)
    }

    pub(crate) fn use_alias(&mut self, alias: Option<usize>, name: NodeId) -> bool {
        let Some(idx) = alias else {
            return true;
        };
        let (origin, origin_span) = {
            let a = &self.interfaces.scope(self.enclosing.module).aliases[idx];
            (a.origin, a.origin_span)
        };
        if self
            .signatures
            .use_import(self.enclosing.module, origin, origin_span)
        {
            return true;
        }
        let span = self.node(name).span;
        let _ = self.problem(
            ErrorCode::CheckProgramWork,
            span,
            "the program needs too much import-checking work",
            None,
            None,
        );
        false
    }

    pub(crate) fn definition(
        &mut self,
        mut name: NodeId,
        mut prefix: Option<NodeId>,
    ) -> Option<(SymRef, u32)> {
        if self.node(name).kind == SyntaxKind::Qualified {
            prefix = self.node(name).children.first().copied().flatten();
            name = self.node(name).children.get(1).copied().flatten()?;
        }
        let own_mod = self.enclosing.module;
        if let Some(pref) = prefix {
            let (target_mod, alias) = self.prefix_module(pref);
            if self.failed {
                return None;
            }
            if target_mod.is_some()
                && self.node(name).kind == SyntaxKind::Name
                && self.node(pref).kind == SyntaxKind::CapName
            {
                let scope = self.interfaces.scope(own_mod);
                let pref_bytes = self.node_text(pref);
                let other = scope
                    .find_symbol_index(pref_bytes)
                    .map(|idx| SymRef::new(own_mod, idx))
                    .or_else(|| scope.find_imported(pref_bytes).map(|imp| imp.symbol));
                if let Some(other_ref) = other
                    && self.interfaces.symbol(other_ref).decl_kind == SyntaxKind::CaseDecl
                {
                    let span = self.node(pref).span;
                    let _ = self.problem(
                        ErrorCode::NameClash,
                        span,
                        "a clash between names",
                        Some(
                            "A clash between names is an error; use the qualified form \
                             (reference 10.3).",
                        ),
                        None,
                    );
                    return None;
                }
            }
            let Some(target) = target_mod else {
                let ty_def = self.definition(pref, None);
                if self.failed {
                    return None;
                }
                let pref_bytes = self.node_text(pref);
                let parameter = self.enclosing_parameter_by_name(pref_bytes).is_some();
                if ty_def.is_some() || is_source_builtin(pref_bytes) || parameter {
                    return None;
                }
                let span = self.node(pref).span;
                let _ = self.problem(
                    ErrorCode::ImportMissing,
                    span,
                    "a module prefix isn't in scope",
                    Some("Use names the modules available to this file (reference 10.3)."),
                    None,
                );
                return None;
            };
            let found = self.find_symbol_in(target, name);
            if let Some((sym_ref, _)) = found {
                let sym = self.interfaces.symbol(sym_ref);
                if let Some(owner_idx) = sym.owner {
                    let owner_ref = SymRef::new(sym.module, owner_idx);
                    if self.interfaces.symbol(owner_ref).exported && !self.visible_data(owner_ref) {
                        return None;
                    }
                }
                if !sym.exported && sym.module != own_mod {
                    let span = self.node(name).span;
                    let decl_span = sym.name_span;
                    let _ = self.problem(
                        ErrorCode::ImportPrivate,
                        span,
                        "everything not on expose is private to the module",
                        Some("Everything not on expose is private to the module (reference 10.1)."),
                        Some(decl_span),
                    );
                    return None;
                }
            }
            if !self.use_alias(alias, name) {
                return None;
            }
            return found;
        }

        if let Some(local_sym) = self.find_symbol_in(own_mod, name) {
            return Some(local_sym);
        }
        let name_bytes = self.node_text(name);
        let imp_match = self
            .interfaces
            .scope(own_mod)
            .find_imported(name_bytes)
            .map(|imp| (imp.origin, imp.origin_span, imp.symbol, imp.count));
        let Some((origin, origin_span, sym_ref, count)) = imp_match else {
            if self.node(name).kind == SyntaxKind::CapName
                && matches!(
                    name_bytes,
                    b"MissingColumn" | b"TypeMismatch" | b"InvalidValue" | b"ExpectedOneRow"
                )
            {
                for i in 0..self.interfaces.len() {
                    let mid = ModuleId(i as u32);
                    let lib = self.interfaces.scope(mid);
                    if !lib.library || lib.name.as_deref() != Some("Sqlite") {
                        continue;
                    }
                    if let Some((found_ref, cnt)) = self.find_symbol_in(mid, name)
                        && self.interfaces.symbol(found_ref).exported
                    {
                        return Some((found_ref, cnt));
                    }
                }
            }
            return None;
        };
        if !self.signatures.use_import(own_mod, origin, origin_span) {
            let span = self.node(name).span;
            let _ = self.problem(
                ErrorCode::CheckProgramWork,
                span,
                "the program needs too much import-checking work",
                None,
                None,
            );
            return None;
        }
        Some((sym_ref, count))
    }

    pub(crate) fn case_receiver(&mut self, name: NodeId) -> bool {
        if self.node(name).kind != SyntaxKind::CapName {
            return false;
        }
        let scope = self.interfaces.scope(self.enclosing.module);
        if self.find_alias_idx(scope, name).is_some() {
            return false;
        }
        if let Some(builtin) = self.resolve_builtin_case(name, None) {
            return builtin.count == 0;
        }
        let Some((sym_ref, _)) = self.definition(name, None) else {
            return false;
        };
        if self.interfaces.symbol(sym_ref).decl_kind != SyntaxKind::CaseDecl {
            return false;
        }
        let Some(data_id) = self.data_type(sym_ref) else {
            return false;
        };
        self.signatures.data[data_id.index()].fields.is_empty()
    }

    pub(crate) fn type_reading(&self, prefix: NodeId, name: NodeId, call: Option<NodeId>) -> bool {
        if builtin_type_arity(self.node_text(prefix)).is_none() {
            return false;
        }
        let name_bytes = self.node_text(name);
        let compare = name_bytes == b"compare";
        if !compare && name_bytes != b"to_text" && name_bytes != b"to_json" {
            return false;
        }
        let Some(call_nid) = call else {
            return compare;
        };
        let count = self
            .node(call_nid)
            .children
            .first()
            .copied()
            .flatten()
            .map_or(0, |args| self.node(args).children.len());
        count == if compare { 2 } else { 1 }
    }

    pub(crate) fn missing_field(
        &mut self,
        span: Span,
        name: Option<&[u8]>,
        declaration: Option<Span>,
    ) -> bool {
        let message = match name {
            None => "the case is missing its unnamed value".to_string(),
            Some(bytes) => {
                let s = String::from_utf8_lossy(bytes);
                if bytes.len() > 128 {
                    let mut end = 128;
                    while end > 0 && !s.is_char_boundary(end) {
                        end -= 1;
                    }
                    format!("the record or case is missing field '{}...'", &s[..end])
                } else {
                    format!("the record or case is missing field '{s}'")
                }
            }
        };
        self.problem(
            ErrorCode::DataArguments,
            span,
            message,
            Some("There are no optional fields; a record or case is built with every field (reference 4)."),
            declaration,
        )
    }

    pub(crate) fn native_definition(&mut self, module: &str, name: NodeId) -> Option<NativeSigId> {
        let own_mod = self.enclosing.module;
        for i in 0..self.interfaces.len() {
            if !self.work() {
                return None;
            }
            let mid = ModuleId(i as u32);
            let scope = self.interfaces.scope(mid);
            if !scope.library || scope.name.as_deref() != Some(module) {
                continue;
            }
            if let Some((sym_ref, _)) = self.find_symbol_in(mid, name) {
                let sym = self.interfaces.symbol(sym_ref);
                if sym.decl_kind == SyntaxKind::Fn && (sym.module == own_mod || sym.exported) {
                    return None;
                }
            }
        }
        let name_bytes = self.node_text(name);
        for (i, nat) in self.signatures.native.iter().enumerate() {
            if nat.module == module && nat.name.as_bytes() == name_bytes {
                return Some(NativeSigId(i as u32));
            }
        }
        None
    }

    pub(crate) fn function_value(
        &mut self,
        ty_id: TypeId,
        type_parameters: Vec<TypeId>,
        requirements: Vec<ParamConstraints>,
    ) -> InferValue {
        let mut params = [None; MO_LIMIT_TYPE_PARAMETERS as usize];
        let Some(term) = self.annotation(ty_id, Some(&mut params), 0) else {
            return InferValue::none();
        };
        let mut out = self.graph(InferValue::with_type(term), 0);
        if out.ty.is_none() {
            return out;
        }
        let count = type_parameters.len();
        if count == 0 {
            return out;
        }
        if !self.charge_arena(count, SIZEOF_PTR) {
            return InferValue::none();
        }
        let mut compact = Vec::with_capacity(count);
        for &tp in &type_parameters {
            let slot = self.signatures.types.get(tp).param_slot().unwrap_or(0);
            let tid = match params[slot] {
                Some(existing) => existing,
                None => {
                    let Some(f) = self.fresh(0) else {
                        return InferValue::none();
                    };
                    params[slot] = Some(f);
                    f
                }
            };
            compact.push(tid);
        }
        out.function_type = Some(ty_id);
        out.parameters = compact.clone();
        if let Some(gid) = out.graph {
            let g = &mut self.emitted[gid.index()];
            g.function_type = Some(ty_id);
            g.type_parameters = type_parameters;
            g.requirements = requirements;
            g.parameters = compact;
        }
        out
    }

    pub(crate) fn user_ability_method_value(
        &mut self,
        ability_sym: SymRef,
        method_name: NodeId,
    ) -> InferValue {
        let mbytes = self.node_text(method_name);
        let Some((_, ab_sig)) = self.signatures.ability_signature_by_symbol(ability_sym) else {
            return InferValue::none();
        };
        let found = ab_sig
            .methods
            .iter()
            .enumerate()
            .find(|(_, m)| m.name.as_bytes() == mbytes)
            .map(|(i, m)| (i as u32, m.ty, ab_sig.self_ty));
        let Some((method_idx, method_ty, self_ty)) = found else {
            let span = self.node(method_name).span;
            let decl_span = self.interfaces.symbol(ability_sym).name_span;
            let _ = self.problem(
                ErrorCode::NameUnknown,
                span,
                "no method with this name on the ability",
                Some("Call a method declared inside ability ... end (reference 9.2)."),
                Some(decl_span),
            );
            return InferValue::none();
        };
        let mut req = ParamConstraints::default();
        req.add(crate::abilities::AbilityRef::User(ability_sym));
        let mut out = self.function_value(method_ty, vec![self_ty], vec![req]);
        out.user_ability = Some((ability_sym, method_idx));
        if let Some(gid) = out.graph {
            self.emitted[gid.index()].user_ability = Some((ability_sym, method_idx));
        }
        out
    }

    pub(crate) fn native_identifier(&mut self, native_id: NativeSigId) -> InferValue {
        let (spec_only, name, qualified, ty_id, type_parameters, requirements) = {
            let nat = &self.signatures.native[native_id.index()];
            (
                nat.spec_only,
                nat.name.clone(),
                nat.qualified.clone(),
                nat.ty,
                nat.type_parameters.clone(),
                nat.requirements.clone(),
            )
        };
        if spec_only && !self.spec {
            let observes = name == "printed" || name == "printed_errors";
            if observes {
                let _ = self.problem(
                    ErrorCode::FakeOutsideSpec,
                    self.span,
                    "printed and printed_errors are read only in a test, example or promise",
                    Some(
                        "They can be used only where every console is a fake: in tests, \
                         examples and promises (reference 12.4).",
                    ),
                    None,
                );
            } else if qualified == "Network.recorded_calls" {
                let _ = self.problem(
                    ErrorCode::FakeOutsideSpec,
                    self.span,
                    "recorded_calls is read only in a test, example or promise",
                    Some(
                        "Network.recorded_calls can be used only where a network is a fake: in \
                         tests, examples and promises (reference 12.4).",
                    ),
                    None,
                );
            } else {
                let _ = self.problem(
                    ErrorCode::FakeOutsideSpec,
                    self.span,
                    "a fake capability is made only in a test, example or promise",
                    Some(
                        "Fakes are made only in tests, examples and promises, never in a \
                         module's constants or its functions (reference 12.4).",
                    ),
                    None,
                );
            }
            return InferValue::none();
        }
        if !self.spec
            && (qualified == "Sqlite.stats" || qualified == "Sqlite.reset_stats")
            && self.forbids_sqlite_test_stats()
        {
            let _ = self.problem(
                ErrorCode::FakeOutsideSpec,
                self.span,
                "Sqlite.stats and Sqlite.reset_stats are used only in a test, example, promise or test helper",
                Some(
                    "Query instrumentation belongs to fake or in-memory test databases, never main, \
                     services, actors or route handlers (reference 12.4).",
                ),
                None,
            );
            return InferValue::none();
        }
        let out = self.function_value(ty_id, type_parameters, requirements);
        if let Some(gid) = out.graph {
            self.emitted[gid.index()].native = Some(qualified);
        }
        out
    }

    pub(crate) fn declared_function(&mut self, sym_ref: SymRef) -> InferValue {
        let mut lo = 0usize;
        let mut hi = self.signatures.functions.len();
        while lo < hi {
            if !self.work() {
                return InferValue::none();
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
        let (ty_opt, type_parameters, requirements) = {
            let sig = &self.signatures.functions[lo];
            (
                sig.ty,
                sig.type_parameters.clone(),
                sig.requirements.clone(),
            )
        };
        let Some(ty_id) = ty_opt else {
            debug_assert!(self.signatures.recovering);
            self.failed = true;
            self.fatal = true;
            self.unavailable = true;
            return InferValue::none();
        };
        let mut out = self.function_value(ty_id, type_parameters, requirements);
        out.symbol = Some(sym_ref);
        let sym = self.interfaces.symbol(sym_ref);
        let fn_scope = self.interfaces.scope(sym.module);
        if !self.spec
            && fn_scope.library
            && fn_scope.name.as_deref() == Some("Network")
            && sym.name == "fake_scripted"
        {
            let _ = self.problem(
                ErrorCode::FakeOutsideSpec,
                self.span,
                "a fake capability is made only in a test, example or promise",
                Some(
                    "Fakes are made only in tests, examples and promises, never in a \
                     module's constants or its functions (reference 12.4).",
                ),
                None,
            );
            return InferValue::none();
        }
        if let Some(out_ty) = out.ty
            && fn_scope.library
            && fn_scope.name.as_deref() == Some("Json")
            && (sym.name == "decode" || sym.name == "decode_strict")
        {
            let Some(input) = self.fresh(0) else {
                return InferValue::none();
            };
            if let Some(args) = self.terms[out_ty.index()].arguments.as_mut() {
                args[0] = input;
            }
            out.json_decode = true;
            if let Some(gid) = out.graph {
                self.emitted[gid.index()].json_decode = true;
            }
        }
        out
    }

    fn forbids_sqlite_test_stats(&self) -> bool {
        let own_scope = self.interfaces.scope(self.enclosing.module);
        if own_scope.library && own_scope.name.as_deref() == Some("Sqlite") {
            return false;
        }
        if self.enclosing.owner_kind != SyntaxKind::Fn {
            return true;
        }
        if !own_scope.library
            && self.enclosing.module == ModuleId(0)
            && self
                .enclosing
                .owner_symbol
                .is_some_and(|s| self.interfaces.symbol(s).name == "main")
        {
            return true;
        }
        false
    }

    pub(crate) fn select_overload(
        &mut self,
        group: SymRef,
        count: u32,
        receiver: TermId,
    ) -> Option<SymRef> {
        if count == 1 {
            return Some(group);
        }
        let r = self.root(receiver);
        if self.terms[r.index()].variable {
            return None;
        }
        let recv_owner = self.terms[r.index()].shape.owner;
        let scope = self.interfaces.scope(group.module);
        for i in 0..count {
            if !self.work() {
                return None;
            }
            let cand_idx = SymIdx(group.symbol.0 + i);
            let cand_sym = scope.symbol(cand_idx);
            if let Some(recv_sym_idx) = cand_sym.receiver
                && recv_owner == TypeOwner::Source(SymRef::new(group.module, recv_sym_idx))
            {
                return Some(SymRef::new(group.module, cand_idx));
            }
        }
        let _ = self.problem(
            ErrorCode::ArgumentType,
            self.span,
            "no overload takes this first argument's type",
            Some(
                "A call picks the function whose first parameter matches its first argument \
                 (reference 5.1).",
            ),
            None,
        );
        None
    }

    pub(crate) fn deferred_function(
        &mut self,
        name: NodeId,
        group: Option<(SymRef, u32)>,
        count: usize,
    ) -> InferValue {
        if !self.charge_arena(1, SIZEOF_DISPATCH) {
            return InferValue::none();
        }
        let Some(fresh_ty) = self.fresh(0) else {
            return InferValue::none();
        };
        let mut out = self.graph(InferValue::with_type(fresh_ty), 0);
        let Some(out_ty) = out.ty else {
            return InferValue::none();
        };
        self.terms[out_ty.index()].deferred = group.is_none();
        let did = DispatchId(self.dispatches.len() as u32);
        self.dispatches.push(Dispatch {
            name,
            group,
            count,
            ty: out_ty,
            graph: out.graph,
            note: None,
            syntax: None,
            call: None,
            arguments: None,
            receiver: InferValue::none(),
            inputs: Vec::new(),
            position: false,
            solved: false,
        });
        out.dispatch = Some(did);
        out
    }

    pub(crate) fn type_scope(&mut self, ty: TermId) -> Option<ModuleId> {
        let term = &self.terms[ty.index()];
        if let Some(sym) = term.shape.owner.as_source() {
            return Some(sym.module);
        }
        if term.shape.kind != SourceTypeKind::Named {
            return None;
        }
        let mod_name = if let Some((prefix, _)) = term.shape.name.split_once('.') {
            prefix.to_string()
        } else {
            term.shape.name.clone()
        };
        for i in 0..self.interfaces.len() {
            if !self.work() {
                return None;
            }
            let mid = ModuleId(i as u32);
            let scope = self.interfaces.scope(mid);
            if scope.library && scope.name.as_deref() == Some(mod_name.as_str()) {
                return Some(mid);
            }
        }
        None
    }

    fn qualified_ability(&mut self, prefix: NodeId, name: NodeId) -> InferValue {
        let pref_bytes = self.node_text(prefix);
        let builtin = builtin_type_arity(pref_bytes);
        let (module, alias) = if builtin.is_some() {
            (None, None)
        } else {
            self.prefix_module(prefix)
        };
        if self.failed {
            return InferValue::none();
        }
        let param_ty = self.enclosing_parameter_by_name(pref_bytes);

        let ty_opt = if let Some((bname, arity)) = builtin {
            let Some(t) = self.native(bname, arity as usize) else {
                return InferValue::none();
            };
            for i in 0..(arity as usize) {
                let Some(f) = self.fresh(0) else {
                    return InferValue::none();
                };
                if let Some(args) = self.terms[t.index()].arguments.as_mut() {
                    args[i] = f;
                }
            }
            Some(t)
        } else if module.is_some() {
            if !self.use_alias(alias, name) {
                return InferValue::none();
            }
            self.fresh(0)
        } else if let Some(pt) = param_ty {
            self.annotation(pt, None, 0)
        } else {
            let def = self.definition(prefix, None);
            if self.failed {
                return InferValue::none();
            }
            let nom_ty = def.and_then(|(s, _)| {
                let sym = self.interfaces.symbol(s);
                if sym.owner.is_none()
                    && matches!(sym.decl_kind, SyntaxKind::Struct | SyntaxKind::Enum)
                {
                    self.signatures
                        .nominal_signature_by_symbol(s)
                        .map(|(_, n)| n.ty)
                } else {
                    None
                }
            });
            let Some(nom_ty) = nom_ty else {
                let (own_stdlib, imported_stdlib) = {
                    let scope = self.interfaces.scope(self.enclosing.module);
                    let own = scope
                        .library
                        .then_some(scope.name.as_deref())
                        .flatten()
                        .and_then(|lib_name| {
                            mo_def::stdlib_types::StdlibTypeId::by_module_and_short(
                                lib_name.as_bytes(),
                                pref_bytes,
                            )
                            .map(|spec| spec.full_name)
                        });
                    let imp = scope
                        .find_imported_builtin(pref_bytes)
                        .map(|ib| (ib.full_name, ib.origin, ib.origin_span));
                    (own, imp)
                };
                if let Some(full_name) = own_stdlib {
                    let Some(t) = self.native(full_name, 0) else {
                        return InferValue::none();
                    };
                    return self.ability_function(InferValue::with_type(t), name);
                }
                if let Some((full_name, origin, origin_span)) = imported_stdlib {
                    if !self
                        .signatures
                        .use_import(self.enclosing.module, origin, origin_span)
                    {
                        let span = self.node(prefix).span;
                        let _ = self.problem(
                            ErrorCode::CheckProgramWork,
                            span,
                            "the program needs too much import-checking work",
                            None,
                            None,
                        );
                        return InferValue::none();
                    }
                    let Some(t) = self.native(full_name, 0) else {
                        return InferValue::none();
                    };
                    return self.ability_function(InferValue::with_type(t), name);
                }
                if self.definition(name, Some(prefix)).is_none() && !self.failed {
                    let _ = self.unfinished();
                }
                return InferValue::none();
            };
            let mut params = [None; MO_LIMIT_TYPE_PARAMETERS as usize];
            self.annotation(nom_ty, Some(&mut params), 0)
        };

        let Some(ty) = ty_opt else {
            return InferValue::none();
        };
        let out = self.ability_function(InferValue::with_type(ty), name);
        if let (Some(gid), Some(mid)) = (out.graph, module) {
            if !self.charge_arena(1, 24) {
                return InferValue::none();
            }
            self.ability_modules.push((gid, mid));
        }
        out
    }

    pub(crate) fn identifier(
        &mut self,
        mut node: NodeId,
        mut prefix: Option<NodeId>,
        expected: Option<TermId>,
    ) -> InferValue {
        if self.node(node).kind == SyntaxKind::Qualified {
            prefix = self.node(node).children.first().copied().flatten();
            let Some(rhs) = self.node(node).children.get(1).copied().flatten() else {
                return InferValue::none();
            };
            node = rhs;
        }
        if let Some(pref) = prefix {
            let pref_bytes = self.node_text(pref);
            if pref_bytes == b"Actor" {
                return self.actor_call(node, None);
            }
        }
        if prefix.is_none() && self.node(node).kind == SyntaxKind::Name {
            let key = self.node_text(node).to_vec();
            let active = self.names.get(&key).and_then(|s| s.active);
            if let Some(lid) = active {
                let span = self.node(node).span;
                if self.checked
                    && self.locals[lid.index()].function != self.lambda_depth
                    && !self.capture_local(lid, span)
                {
                    return InferValue::none();
                }
                self.locals[lid.index()].used = true;
                let (ty, name, binding) = {
                    let l = &self.locals[lid.index()];
                    (l.ty, l.name, l.binding)
                };
                return InferValue {
                    ty: Some(ty),
                    binding: Some(name),
                    bound: binding,
                    ..InferValue::default()
                };
            }
        }

        if let Some(builtin) = self.resolve_builtin_case_for_type(node, prefix, expected) {
            return self.builtin_construct(builtin, None, expected);
        }
        let node_bytes = self.node_text(node);
        if let Some(pref) = prefix
            && self.node(pref).kind == SyntaxKind::CapName
        {
            let pref_def = self.definition(pref, None);
            if self.failed {
                return InferValue::none();
            }
            if let Some((ab_sym, _)) = pref_def
                && self.interfaces.symbol(ab_sym).decl_kind == SyntaxKind::Ability
            {
                return self.user_ability_method_value(ab_sym, node);
            }
        }
        if let Some(pref) = prefix
            && matches!(node_bytes, b"to_text" | b"compare" | b"to_json")
        {
            return self.qualified_ability(pref, node);
        }

        let def = self.definition(node, prefix);
        if self.failed {
            return InferValue::none();
        }
        let Some((sym_ref, count)) = def else {
            if let Some(pref) = prefix {
                let scope = self.interfaces.scope(self.enclosing.module);
                let caller_library = scope.library;
                let alias = self.find_alias_idx(scope, pref);
                let pbytes = if let Some(idx) = alias {
                    let target = self.interfaces.scope(scope.aliases[idx].module);
                    if target.library {
                        target.name.as_deref().unwrap_or("").as_bytes()
                    } else {
                        b""
                    }
                } else {
                    self.node_text(pref)
                };
                let nbytes = self.node_text(node);
                let found_nat = (caller_library
                    || !crate::modules::is_private_stdlib_native(pbytes, nbytes))
                .then(|| {
                    self.signatures.native.iter().position(|nat| {
                        nat.module.as_bytes() == pbytes && nat.name.as_bytes() == nbytes
                    })
                })
                .flatten();
                if let Some(idx) = found_nat {
                    if !self.use_alias(alias, node) {
                        return InferValue::none();
                    }
                    return self.native_identifier(NativeSigId(idx as u32));
                }
            } else {
                let nbytes = self.node_text(node);
                let own_mod = self.enclosing.module;
                let (own_lib_name, imported_nat) = {
                    let scope = self.interfaces.scope(own_mod);
                    let lib_name = scope.library.then(|| scope.name.clone()).flatten();
                    let imp = scope
                        .find_imported_native(nbytes)
                        .map(|n| (n.module, n.name, n.origin, n.origin_span));
                    (lib_name, imp)
                };
                if let Some(lib_name) = own_lib_name
                    && let Some(idx) = self
                        .signatures
                        .native
                        .iter()
                        .position(|nat| nat.module == lib_name && nat.name.as_bytes() == nbytes)
                {
                    return self.native_identifier(NativeSigId(idx as u32));
                }
                if let Some((mod_name, fn_name, origin, origin_span)) = imported_nat
                    && let Some(idx) = self
                        .signatures
                        .native
                        .iter()
                        .position(|nat| nat.module == mod_name && nat.name == fn_name)
                {
                    if !self.signatures.use_import(own_mod, origin, origin_span) {
                        let span = self.node(node).span;
                        let _ = self.problem(
                            ErrorCode::CheckProgramWork,
                            span,
                            "the program needs too much import-checking work",
                            None,
                            None,
                        );
                        return InferValue::none();
                    }
                    return self.native_identifier(NativeSigId(idx as u32));
                }
            }
            if prefix.is_some() {
                let span = self.node(node).span;
                let _ = self.problem(
                    ErrorCode::NameUnknown,
                    span,
                    UNKNOWN_MEMBER_MSG,
                    Some(
                        "T.f names a function in the module of T, or one T has through its \
                         abilities (reference 5.4, 10.3).",
                    ),
                    None,
                );
            } else if matches!(
                self.node(node).kind,
                SyntaxKind::CapName | SyntaxKind::Qualified
            ) {
                let span = self.node(node).span;
                let hint = self.filesystem_case_hint(node);
                let replacement = match self.node_text(node) {
                    b"True" => Some("true"),
                    b"False" => Some("false"),
                    _ => None,
                };
                let _ = self.problem(
                    ErrorCode::NameUnknown,
                    span,
                    "no value of this name is visible",
                    Some(
                        hint.as_deref()
                            .unwrap_or("Use a visible name or a declared case (reference 10.3)."),
                    ),
                    None,
                );
                if let Some(replacement) = replacement
                    && let Some(error) = &mut self.error
                    && error.code == ErrorCode::NameUnknown
                    && error.primary.span == span
                {
                    error.fixes.push(Fix::new(
                        Some("use a lowercase boolean".into()),
                        vec![Edit::new(span, replacement)],
                    ));
                }
            } else {
                let key = self.node_text(node).to_vec();
                let expired = self.names.get(&key).and_then(|s| s.expired);
                if let Some(exp_id) = expired
                    && self
                        .error
                        .as_ref()
                        .is_some_and(|e| e.code == ErrorCode::UnusedName)
                    && self.error_unused == Some(exp_id)
                {
                    self.error = None;
                }
                let habit = if !self.names.contains_key(&key) {
                    self.length_habit(node)
                } else {
                    None
                };
                let span = self.node(node).span;
                let _ = self.problem(
                    ErrorCode::NameUnknown,
                    span,
                    "a name isn't visible in this block",
                    Some(habit.unwrap_or(
                        "A local name is visible from its binding to the end of its block \
                         (reference 6.1).",
                    )),
                    None,
                );
            }
            return InferValue::none();
        };

        let decl_kind = self.interfaces.symbol(sym_ref).decl_kind;
        if matches!(decl_kind, SyntaxKind::Struct | SyntaxKind::CaseDecl) {
            let Some(data_id) = self.data_type(sym_ref) else {
                debug_assert!(self.unavailable);
                return InferValue::none();
            };
            let data_ty = self.signatures.data[data_id.index()].ty;
            let owner_sym = self
                .signatures
                .types
                .get(data_ty)
                .owner
                .as_source()
                .unwrap_or(sym_ref);
            if !self.visible_data(owner_sym) {
                return InferValue::none();
            }
            if self.signatures.data[data_id.index()].fields.is_empty() {
                let mut params = [None; MO_LIMIT_TYPE_PARAMETERS as usize];
                let Some(inst) = self.annotation(data_ty, Some(&mut params), 0) else {
                    return InferValue::none();
                };
                let out = self.graph(
                    InferValue {
                        ty: Some(inst),
                        symbol: Some(sym_ref),
                        ..InferValue::default()
                    },
                    0,
                );
                if let Some(gid) = out.graph {
                    self.emitted[gid.index()].generic = Some(data_ty);
                    self.emitted[gid.index()].instantiated = out.ty;
                }
                return out;
            }
            let (field_name, field_span) = {
                let f = self.signatures.data[data_id.index()].field_by_index(0);
                (f.name.clone(), f.name_span)
            };
            let span = self.node(node).span;
            let _ = self.missing_field(span, field_name.as_deref().map(str::as_bytes), field_span);
            return InferValue::none();
        }

        if decl_kind == SyntaxKind::Actor {
            let span = self.node(node).span;
            let decl_span = self.interfaces.symbol(sym_ref).name_span;
            let _ = self.problem(
                ErrorCode::ActorBlock,
                span,
                "an actor type is not a value",
                Some(
                    "Receive an actor handle as a parameter on main or call Actor.start(<Type>) \
                     in a test (reference 11.7).",
                ),
                Some(decl_span),
            );
            return InferValue::none();
        }

        if decl_kind == SyntaxKind::Ability {
            let span = self.node(node).span;
            let decl_span = self.interfaces.symbol(sym_ref).name_span;
            let _ = self.problem(
                ErrorCode::AbilityMissing,
                span,
                "an ability is not a value",
                Some(
                    "Use an ability in a where bound or call its methods as A.method(x) or \
                     x.method (reference 9.2).",
                ),
                Some(decl_span),
            );
            return InferValue::none();
        }

        let is_const = decl_kind == SyntaxKind::Const;
        if decl_kind != SyntaxKind::Fn && !is_const {
            let _ = self.unfinished();
            return InferValue::none();
        }

        if prefix.is_none() && self.node(node).kind == SyntaxKind::Name {
            let key = self.node_text(node).to_vec();
            let span = self.node(node).span;
            if !self.ensure_slot(&key) {
                return InferValue::none();
            }
            if let Some(local_span) = self.names.get(&key).and_then(|s| s.local_name) {
                let _ = self.problem(
                    ErrorCode::BindRepeated,
                    span,
                    "a name means both a local and a module function",
                    Some(
                        "A function can't refer to its module's function by a name it uses for a \
                         local (reference 6.1).",
                    ),
                    Some(local_span),
                );
                return InferValue::none();
            }
            if let Some(slot) = self.names.get_mut(&key) {
                slot.module_use = Some(span);
            }
        }

        if is_const {
            let span = self.node(node).span;
            let const_res = match self.constants.as_deref_mut() {
                None => None,
                Some(consts) => {
                    let idx = consts.index_by_symbol(sym_ref);
                    if let Some(ty_id) = consts.items[idx].1 {
                        Some(Ok(ty_id))
                    } else {
                        if !consts.done[idx] {
                            consts.pending = Some((idx, span));
                        }
                        Some(Err(()))
                    }
                }
            };
            return match const_res {
                None => {
                    let _ = self.unfinished();
                    InferValue::none()
                }
                Some(Err(())) => {
                    self.failed = true;
                    self.fatal = true;
                    self.unavailable = true;
                    InferValue::none()
                }
                Some(Ok(const_ty)) => {
                    let Some(t) = self.annotation(const_ty, None, 0) else {
                        return InferValue::none();
                    };
                    self.graph(
                        InferValue {
                            ty: Some(t),
                            symbol: Some(sym_ref),
                            ..InferValue::default()
                        },
                        0,
                    )
                }
            };
        }

        if count > 1 {
            return self.deferred_function(node, Some((sym_ref, count)), count as usize);
        }
        self.declared_function(sym_ref)
    }

    pub(crate) fn infer_as(
        &mut self,
        node: NodeId,
        expected: Option<TermId>,
        code: Option<ErrorCode>,
    ) -> InferValue {
        let saved = self.expectation;
        self.expectation = code;
        let v = self.infer_expression(node, expected);
        self.expectation = saved;
        v
    }

    pub(crate) fn infer_discard(&mut self, node: NodeId) -> InferValue {
        let mut v = self.infer_expression(node, None);
        if v.ty.is_some() {
            if let Some(tail) = self.notes_tail {
                self.notes[tail.index()].discarded = !v.never;
            }
            v.ty = self.native("Unit", 0);
        }
        v
    }

    pub(crate) fn is_lambda_argument(&self, mut node: NodeId) -> bool {
        while self.node(node).kind == SyntaxKind::Group {
            let Some(inner) = self.node(node).children.first().copied().flatten() else {
                break;
            };
            node = inner;
        }
        self.node(node).kind == SyntaxKind::Lambda
    }

    pub(crate) fn order_notes(&mut self, mut before: Option<NoteId>, ranges: &[NoteRange]) {
        for r in ranges {
            if let Some(b) = before {
                self.notes[b.index()].next = r.first;
            } else {
                self.notes_head = r.first;
            }
            before = r.last;
        }
        if let Some(b) = before {
            self.notes[b.index()].next = None;
        }
        self.notes_tail = before;
    }

    pub(crate) fn note_span(&self, id: NoteId) -> Span {
        let n = &self.notes[id.index()];
        if let Some(nid) = n.syntax {
            self.node(nid).span
        } else if let Some((_, span)) = n.synthetic_name {
            span
        } else {
            Span::NONE
        }
    }
}
