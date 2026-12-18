use mo_base::{DiagBag, Edit, Fix};
use mo_def::ErrorCode;
use mo_def::limits::MO_LIMIT_TYPE_PARAMETERS;
use mo_syntax::{NodeId, SyntaxKind, TokenKind};

use crate::checked::{CheckedOr, ServiceReply};
use crate::ids::{CheckedServiceId, DataSigId, SymRef, TypeId};
use crate::signatures::{json_type, resolve_expression_type_in};
use mo_def::stdlib_types::{StdlibFieldType, StdlibTypeId};

use crate::types::{BuiltinCase, SourceTypeKind, TypeOwner, builtin_case_by_type};

use super::{
    FailureCheck, FailureId, InferState, InferValue, NUM_ARITH, NoteRange, SIZEOF_FAILURE,
    SIZEOF_PTR, TermId, TermShape, UNKNOWN_MEMBER_MSG,
};

impl<'a> InferState<'a> {
    pub(crate) fn builtin_template(&mut self, data: &BuiltinCase) -> Option<TypeId> {
        if data.ty == "Option" {
            Some(self.signatures.types.intern_option_template())
        } else if data.ty == "Result" {
            Some(self.signatures.types.intern_result_template())
        } else {
            None
        }
    }

    pub(crate) fn builtin_type(
        &mut self,
        data: &BuiltinCase,
        expected: Option<TermId>,
    ) -> Option<TermId> {
        let ty = self.native(data.ty, data.parameters as usize)?;
        for i in 0..(data.parameters as usize) {
            let f = self.fresh(0)?;
            if let Some(args) = self.terms[ty.index()].arguments.as_mut() {
                args[i] = f;
            }
        }
        if let Some(exp) = expected
            && !self.unify(ty, exp, 0)
        {
            return None;
        }
        Some(ty)
    }

    pub(crate) fn builtin_field(&self, data: &BuiltinCase, arg: NodeId) -> Option<u32> {
        let node = self.node(arg);
        if data.is_unnamed() {
            return if node.kind == SyntaxKind::NamedArg {
                None
            } else {
                Some(0)
            };
        }
        if node.kind == SyntaxKind::NamedArg
            && let Some(fname) = node.children.first().copied().flatten()
        {
            let text = self.node_text(fname);
            for (i, field) in data.fields.iter().take(data.count as usize).enumerate() {
                if field.is_some_and(|f| f.as_bytes() == text) {
                    return Some(i as u32);
                }
            }
        }
        None
    }

    fn stdlib_field_term(&mut self, ft: StdlibFieldType) -> Option<TermId> {
        match ft {
            StdlibFieldType::Bool => self.native("Bool", 0),
            StdlibFieldType::Int => self.native("Int", 0),
            StdlibFieldType::Char => self.native("Char", 0),
            StdlibFieldType::Text => self.native("Text", 0),
            StdlibFieldType::Bytes => self.native("Bytes", 0),
            StdlibFieldType::Time => self.native("Time", 0),
            StdlibFieldType::NetworkError => self.native("NetworkError", 0),
            StdlibFieldType::OptionInt => {
                let opt = self.native("Option", 1)?;
                let int_t = self.native("Int", 0)?;
                if let Some(args) = self.terms[opt.index()].arguments.as_mut() {
                    args[0] = int_t;
                }
                Some(opt)
            }
            StdlibFieldType::ListText => {
                let list = self.native("List", 1)?;
                let txt = self.native("Text", 0)?;
                if let Some(args) = self.terms[list.index()].arguments.as_mut() {
                    args[0] = txt;
                }
                Some(list)
            }
            StdlibFieldType::ListTextPair => {
                let txt1 = self.native("Text", 0)?;
                let txt2 = self.native("Text", 0)?;
                let pair = self.make_type(crate::infer::TermShape {
                    kind: SourceTypeKind::Tuple,
                    name: "()".to_string(),
                    module: None,
                    owner: TypeOwner::None,
                    arity: 2,
                })?;
                if let Some(args) = self.terms[pair.index()].arguments.as_mut() {
                    args[0] = txt1;
                    args[1] = txt2;
                }
                let list = self.native("List", 1)?;
                if let Some(args) = self.terms[list.index()].arguments.as_mut() {
                    args[0] = pair;
                }
                Some(list)
            }
            StdlibFieldType::Stdlib(id) => self.native(id.spec().full_name, 0),
            StdlibFieldType::ListStdlib(id) => {
                let list = self.native("List", 1)?;
                let elem = self.native(id.spec().full_name, 0)?;
                if let Some(args) = self.terms[list.index()].arguments.as_mut() {
                    args[0] = elem;
                }
                Some(list)
            }
        }
    }

    pub(crate) fn builtin_part(
        &mut self,
        data: &BuiltinCase,
        ty: TermId,
        index: u32,
    ) -> Option<TermId> {
        debug_assert!(index < data.count);
        if let Some(spec) = StdlibTypeId::by_full_name(data.ty) {
            let case_idx = (data.key - data.first_key) as usize;
            let ft = spec.cases[case_idx].fields[index as usize].ty;
            return self.stdlib_field_term(ft);
        }
        if data.ty == "Process.SpawnOptions" {
            return self.native("Int", 0);
        }
        if data.ty == "Process.InboxItem" && data.name != "Message" {
            return self.native(
                match (data.name, index) {
                    ("Down", 0) => "MonitorRef",
                    ("Exit", 0) => "ProcessId",
                    _ => "Process.ExitReason",
                },
                0,
            );
        }
        if data.ty == "HttpServer.ServerError" {
            let kind = match (data.name, index) {
                ("BindDenied" | "AddressInUse", 1) | ("BodyTooLarge", 0) => "Int",
                _ => "Text",
            };
            return self.native(kind, 0);
        }
        if data.ty == "HttpServer.WsMessage" {
            let kind = match (data.name, index) {
                ("WsBytes", _) => "Bytes",
                ("WsClosed", 0) => "Int",
                _ => "Text",
            };
            return self.native(kind, 0);
        }
        if data.ty == "Sqlite.Value" {
            let kind = match data.name {
                "Integer" => "Int",
                "Real" => "Float",
                "String" => "Text",
                _ => "Bytes",
            };
            return self.native(kind, 0);
        }
        if data.ty == "Sqlite.Rows" {
            let element = if index == 0 {
                self.native("Text", 0)?
            } else {
                let inner = self.native("List", 1)?;
                let sv = self.native("Sqlite.Value", 0)?;
                if let Some(args) = self.terms[inner.index()].arguments.as_mut() {
                    args[0] = sv;
                }
                inner
            };
            let list = self.native("List", 1)?;
            if let Some(args) = self.terms[list.index()].arguments.as_mut() {
                args[0] = element;
            }
            return Some(list);
        }
        if data.is_unnamed() {
            return self.argument(ty, data.parameter as usize);
        }
        let field_ty_name = if index == 0 {
            "Text"
        } else if data.name == "Entry" {
            "EntryKind"
        } else if data.name == "Refused" {
            "Int"
        } else {
            "Text"
        };
        self.native(field_ty_name, 0)
    }

    pub(crate) fn builtin_construct(
        &mut self,
        data: &'static BuiltinCase,
        args: Option<NodeId>,
        expected: Option<TermId>,
    ) -> InferValue {
        let Some(ty) = self.builtin_type(data, expected) else {
            return InferValue::none();
        };
        let arg_children = args
            .map(|a| self.node(a).children.clone())
            .unwrap_or_default();
        let arg_count = arg_children.len() as u32;
        let args_span = args.map_or(self.span, |a| self.node(a).span);
        if arg_count < data.count {
            let mut provided = vec![false; data.count as usize];
            for ch in &arg_children {
                if let Some(arg_nid) = *ch
                    && let Some(idx) = self.builtin_field(data, arg_nid)
                    && idx < data.count
                {
                    provided[idx as usize] = true;
                }
            }
            for (i, &is_provided) in provided.iter().enumerate().take(data.count as usize) {
                if is_provided {
                    continue;
                }
                let _ = self.missing_field(args_span, data.fields[i].map(str::as_bytes), None);
                return InferValue::none();
            }
            debug_assert!(false);
        }
        if arg_count != data.count {
            let _ = self.problem(
                ErrorCode::DataArguments,
                args_span,
                "the case hasn't been given every field",
                Some(
                    "A case is built with every named field or its one unnamed value \
                     (reference 4).",
                ),
                None,
            );
            return InferValue::none();
        }
        let mut seen = vec![false; data.count as usize];
        let mut out = self.graph(
            InferValue {
                ty: Some(ty),
                builtin_case: Some(data),
                ..InferValue::default()
            },
            data.count as usize,
        );
        if out.ty.is_none() {
            return out;
        }
        if let Some(gid) = out.graph {
            let tmpl = self.builtin_template(data);
            self.emitted[gid.index()].generic = tmpl;
            self.emitted[gid.index()].instantiated = Some(ty);
        }
        for (i, ch) in arg_children.iter().enumerate() {
            let Some(arg_nid) = *ch else {
                return InferValue::none();
            };
            let idx_opt = self.builtin_field(data, arg_nid);
            let Some(idx) = idx_opt.filter(|&k| !seen[k as usize]) else {
                let span = self.node(arg_nid).span;
                let _ = self.problem(
                    ErrorCode::DataArguments,
                    span,
                    "a supplied field doesn't match the case",
                    Some(
                        "A case is built with every named field once or its one unnamed value \
                         (reference 4).",
                    ),
                    None,
                );
                return InferValue::none();
            };
            seen[idx as usize] = true;
            let Some(field_ty) = self.builtin_part(data, ty, idx) else {
                return InferValue::none();
            };
            let val_nid = if self.node(arg_nid).kind == SyntaxKind::NamedArg {
                let Some(rhs) = self.node(arg_nid).children.get(1).copied().flatten() else {
                    return InferValue::none();
                };
                rhs
            } else {
                arg_nid
            };
            let mut v = self.infer_expression(val_nid, Some(field_ty));
            if v.ty.is_none() {
                return InferValue::none();
            }
            if self.checked {
                if self.node(arg_nid).kind == SyntaxKind::NamedArg {
                    let supplied = self.graph(
                        InferValue {
                            ty: v.ty,
                            never: v.never,
                            ..InferValue::default()
                        },
                        1,
                    );
                    if supplied.ty.is_none() {
                        return supplied;
                    }
                    if let Some(sgid) = supplied.graph {
                        self.emitted[sgid.index()].field = Some(idx);
                        self.emitted[sgid.index()].operands[0] = v.note;
                    }
                    if !self.record_syntax(arg_nid, supplied) {
                        return InferValue::none();
                    }
                    v.note = self.notes_tail;
                }
                if let Some(gid) = out.graph {
                    self.emitted[gid.index()].operands[i] = v.note;
                }
            }
            out.never = out.never || v.never;
        }
        out
    }

    pub(crate) fn construct(
        &mut self,
        data_id: DataSigId,
        args: NodeId,
        expected: Option<TermId>,
    ) -> InferValue {
        let (data_sym, data_ty, owner_sym, field_count, unnamed) = {
            let d = &self.signatures.data[data_id.index()];
            let owner = self
                .signatures
                .types
                .get(d.ty)
                .owner
                .as_source()
                .unwrap_or(d.symbol);
            (d.symbol, d.ty, owner, d.fields.len(), d.unnamed)
        };
        if !self.visible_data(owner_sym) {
            return InferValue::none();
        }
        let mut parameters = [None; MO_LIMIT_TYPE_PARAMETERS as usize];
        let Some(ty) = self.annotation(data_ty, Some(&mut parameters), 0) else {
            return InferValue::none();
        };
        if let Some(exp) = expected
            && !self.unify(ty, exp, 0)
        {
            return InferValue::none();
        }
        let arg_children = self.node(args).children.clone();
        let arg_count = arg_children.len();
        let mut out = self.graph(
            InferValue {
                ty: Some(ty),
                symbol: Some(data_sym),
                ..InferValue::default()
            },
            arg_count,
        );
        if out.ty.is_none() {
            return out;
        }
        if let Some(gid) = out.graph {
            self.emitted[gid.index()].generic = Some(data_ty);
            self.emitted[gid.index()].instantiated = Some(ty);
        }
        if !self.charge_arena(field_count, 1)
            || !self.charge_arena(arg_count, SIZEOF_PTR)
            || !self.charge_arena(arg_count, 16)
        {
            return InferValue::none();
        }
        let mut seen = vec![false; field_count];
        let mut selected: Vec<(u32, TypeId)> = Vec::with_capacity(arg_count);
        for ch in &arg_children {
            let Some(arg_nid) = *ch else {
                return InferValue::none();
            };
            let arg_kind = self.node(arg_nid).kind;
            let matched = if unnamed && arg_kind != SyntaxKind::NamedArg {
                self.signatures.data[data_id.index()]
                    .fields
                    .first()
                    .map(|f| (f.index, f.ty, f.name_span))
            } else if arg_kind == SyntaxKind::NamedArg {
                self.node(arg_nid)
                    .children
                    .first()
                    .copied()
                    .flatten()
                    .and_then(|fname| {
                        let bytes = self.node_text(fname);
                        self.signatures.data[data_id.index()]
                            .find_field(bytes)
                            .map(|f| (f.index, f.ty, f.name_span))
                    })
            } else {
                None
            };
            let Some((fidx, fty, fspan)) = matched else {
                let span = self.node(arg_nid).span;
                let decl_span = self.interfaces.symbol(data_sym).name_span;
                let _ = self.problem(
                    ErrorCode::DataArguments,
                    span,
                    "a supplied field doesn't match the record or case",
                    Some(
                        "A record or case is built by naming every field once, or from its one \
                         unnamed value (reference 4).",
                    ),
                    Some(decl_span),
                );
                return InferValue::none();
            };
            if seen[fidx as usize] {
                let span = self.node(arg_nid).span;
                let _ = self.problem(
                    ErrorCode::DataArguments,
                    span,
                    "a supplied field doesn't match the record or case",
                    Some(
                        "A record or case is built by naming every field once, or from its one \
                         unnamed value (reference 4).",
                    ),
                    fspan,
                );
                return InferValue::none();
            }
            seen[fidx as usize] = true;
            selected.push((fidx, fty));
        }
        for (i, &was_seen) in seen.iter().enumerate() {
            if was_seen {
                continue;
            }
            let (fname, fspan) = {
                let f = self.signatures.data[data_id.index()].field_by_index(i);
                (f.name.clone(), f.name_span)
            };
            let span = self.node(args).span;
            let _ = self.missing_field(span, fname.as_deref().map(str::as_bytes), fspan);
            return InferValue::none();
        }
        let mut ranges = vec![
            NoteRange {
                first: None,
                last: None,
            };
            arg_count
        ];
        let mut never = false;
        let before = self.notes_tail;
        for pass in 0..2 {
            for (i, ch) in arg_children.iter().enumerate() {
                let Some(arg_nid) = *ch else {
                    return InferValue::none();
                };
                let value_nid = if unnamed {
                    arg_nid
                } else {
                    let Some(rhs) = self.node(arg_nid).children.get(1).copied().flatten() else {
                        return InferValue::none();
                    };
                    rhs
                };
                if self.is_lambda_argument(value_nid) != (pass != 0) {
                    continue;
                }
                let (fidx, fty) = selected[i];
                let Some(wanted) = self.annotation(fty, Some(&mut parameters), 0) else {
                    return InferValue::none();
                };
                let previous = self.notes_tail;
                let mut v = self.infer_as(value_nid, Some(wanted), Some(ErrorCode::ArgumentType));
                if v.ty.is_none() {
                    return InferValue::none();
                }
                if let Some(tail) = self.notes_tail {
                    self.notes[tail.index()].field_index = Some(fidx);
                }
                if self.checked {
                    if !unnamed {
                        let supplied = self.graph(
                            InferValue {
                                ty: v.ty,
                                never: v.never,
                                ..InferValue::default()
                            },
                            1,
                        );
                        if supplied.ty.is_none() {
                            return supplied;
                        }
                        if let Some(sgid) = supplied.graph {
                            self.emitted[sgid.index()].field = Some(fidx);
                            self.emitted[sgid.index()].operands[0] = v.note;
                        }
                        if !self.record_syntax(arg_nid, supplied) {
                            return InferValue::none();
                        }
                        v.note = self.notes_tail;
                    }
                    if let Some(gid) = out.graph {
                        self.emitted[gid.index()].operands[i] = v.note;
                    }
                }
                let first = match previous {
                    None => self.notes_head,
                    Some(prev) => self.notes[prev.index()].next,
                };
                ranges[i] = NoteRange {
                    first,
                    last: self.notes_tail,
                };
                never = never || v.never;
            }
        }
        self.order_notes(before, &ranges);
        out.never = never;
        out
    }

    pub(crate) fn infer_record_update(
        &mut self,
        base: InferValue,
        args: NodeId,
        expected: Option<TermId>,
    ) -> InferValue {
        let Some(base_ty) = base.ty else {
            return InferValue::none();
        };
        let root = self.root(base_ty);
        let (variable, kind, owner, arity) = {
            let t = &self.terms[root.index()];
            (t.variable, t.shape.kind, t.shape.owner, t.shape.arity)
        };
        let invalid = |p: &mut Self| {
            let span = p.node(args).span;
            let _ = p.problem(
                ErrorCode::DataArguments,
                span,
                "with updates a record value",
                Some(
                    "A functional record update applies to a visible record type (reference 4.1).",
                ),
                None,
            );
        };
        if variable || kind != SourceTypeKind::Named {
            invalid(self);
            return InferValue::none();
        }
        let Some(owner_sym) = owner.as_source() else {
            let name = self.terms[root.index()].shape.name.clone();
            if let Some(spec) = StdlibTypeId::by_full_name(&name)
                && spec.is_struct
            {
                return self.infer_stdlib_record_update(base, base_ty, spec, args, expected);
            }
            invalid(self);
            return InferValue::none();
        };
        if self.interfaces.symbol(owner_sym).decl_kind != SyntaxKind::Struct {
            invalid(self);
            return InferValue::none();
        }
        let Some(data_id) = self.data_type(owner_sym) else {
            invalid(self);
            return InferValue::none();
        };
        if !self.visible_data(owner_sym) {
            return InferValue::none();
        }
        if let Some(exp) = expected
            && !self.unify_as(base_ty, exp, Some(ErrorCode::TypeMismatch))
        {
            return InferValue::none();
        }
        let (data_sym, data_ty, field_count) = {
            let d = &self.signatures.data[data_id.index()];
            (d.symbol, d.ty, d.fields.len())
        };
        let mut parameters = [None; MO_LIMIT_TYPE_PARAMETERS as usize];
        let owner_arg_types = self.signatures.types.get(data_ty).arguments.clone();
        for (i, param_ty) in owner_arg_types.iter().enumerate().take(arity) {
            if let Some(slot) = self.signatures.types.get(*param_ty).param_slot() {
                parameters[slot] = self.argument(root, i);
            }
        }
        let arg_children = self.node(args).children.clone();
        let arg_count = arg_children.len();
        if !self.charge_arena(field_count, 1)
            || !self.charge_arena(arg_count, SIZEOF_PTR)
            || !self.charge_arena(arg_count, 16)
        {
            return InferValue::none();
        }
        let mut seen = vec![false; field_count];
        let mut selected: Vec<(u32, TypeId)> = Vec::with_capacity(arg_count);
        for ch in &arg_children {
            let Some(arg_nid) = *ch else {
                return InferValue::none();
            };
            let matched = if self.node(arg_nid).kind == SyntaxKind::NamedArg {
                self.node(arg_nid)
                    .children
                    .first()
                    .copied()
                    .flatten()
                    .and_then(|fname| {
                        let bytes = self.node_text(fname);
                        self.signatures.data[data_id.index()]
                            .find_field(bytes)
                            .map(|f| (f.index, f.ty, f.name_span))
                    })
            } else {
                None
            };
            let Some((fidx, fty, fspan)) = matched else {
                let span = self.node(arg_nid).span;
                let decl_span = self.interfaces.symbol(data_sym).name_span;
                let _ = self.problem(
                    ErrorCode::DataArguments,
                    span,
                    "a supplied field doesn't match the record",
                    Some("A record update names existing fields of the record, each at most once."),
                    Some(decl_span),
                );
                return InferValue::none();
            };
            if seen[fidx as usize] {
                let span = self.node(arg_nid).span;
                let _ = self.problem(
                    ErrorCode::DataArguments,
                    span,
                    "a supplied field doesn't match the record",
                    Some("A record update names existing fields of the record, each at most once."),
                    fspan,
                );
                return InferValue::none();
            }
            seen[fidx as usize] = true;
            selected.push((fidx, fty));
        }
        let mut out = self.graph(
            InferValue {
                ty: Some(base_ty),
                symbol: Some(data_sym),
                never: base.never,
                ..InferValue::default()
            },
            arg_count + 1,
        );
        if out.ty.is_none() {
            return out;
        }
        if let Some(gid) = out.graph {
            let g = &mut self.emitted[gid.index()];
            g.generic = Some(data_ty);
            g.instantiated = Some(base_ty);
            g.operands[0] = base.note;
        }
        let mut ranges = vec![
            NoteRange {
                first: None,
                last: None,
            };
            arg_count
        ];
        let mut never = base.never;
        let before = self.notes_tail;
        for pass in 0..2 {
            for (i, ch) in arg_children.iter().enumerate() {
                let Some(arg_nid) = *ch else {
                    return InferValue::none();
                };
                let Some(value_nid) = self.node(arg_nid).children.get(1).copied().flatten() else {
                    return InferValue::none();
                };
                if self.is_lambda_argument(value_nid) != (pass != 0) {
                    continue;
                }
                let (fidx, fty) = selected[i];
                let Some(wanted) = self.annotation(fty, Some(&mut parameters), 0) else {
                    return InferValue::none();
                };
                let previous = self.notes_tail;
                let mut v = self.infer_as(value_nid, Some(wanted), Some(ErrorCode::ArgumentType));
                if v.ty.is_none() {
                    return InferValue::none();
                }
                if let Some(tail) = self.notes_tail {
                    self.notes[tail.index()].field_index = Some(fidx);
                }
                if self.checked {
                    let supplied = self.graph(
                        InferValue {
                            ty: v.ty,
                            never: v.never,
                            ..InferValue::default()
                        },
                        1,
                    );
                    if supplied.ty.is_none() {
                        return supplied;
                    }
                    if let Some(sgid) = supplied.graph {
                        self.emitted[sgid.index()].field = Some(fidx);
                        self.emitted[sgid.index()].operands[0] = v.note;
                    }
                    if !self.record_syntax(arg_nid, supplied) {
                        return InferValue::none();
                    }
                    v.note = self.notes_tail;
                    if let Some(gid) = out.graph {
                        self.emitted[gid.index()].operands[i + 1] = v.note;
                    }
                }
                let first = match previous {
                    None => self.notes_head,
                    Some(prev) => self.notes[prev.index()].next,
                };
                ranges[i] = NoteRange {
                    first,
                    last: self.notes_tail,
                };
                never = never || v.never;
            }
        }
        self.order_notes(before, &ranges);
        out.never = never;
        out
    }

    fn infer_stdlib_record_update(
        &mut self,
        base: InferValue,
        base_ty: TermId,
        spec: &'static mo_def::stdlib_types::StdlibTypeSpec,
        args: NodeId,
        expected: Option<TermId>,
    ) -> InferValue {
        if let Some(exp) = expected
            && !self.unify_as(base_ty, exp, Some(ErrorCode::TypeMismatch))
        {
            return InferValue::none();
        }
        let fields = spec.cases[0].fields;
        let arg_children = self.node(args).children.clone();
        let arg_count = arg_children.len();
        if !self.charge_arena(fields.len(), 1)
            || !self.charge_arena(arg_count, SIZEOF_PTR)
            || !self.charge_arena(arg_count, 16)
        {
            return InferValue::none();
        }
        let mut seen = vec![false; fields.len()];
        let mut selected: Vec<(u32, StdlibFieldType)> = Vec::with_capacity(arg_count);
        for ch in &arg_children {
            let Some(arg_nid) = *ch else {
                return InferValue::none();
            };
            let matched = if self.node(arg_nid).kind == SyntaxKind::NamedArg {
                self.node(arg_nid)
                    .children
                    .first()
                    .copied()
                    .flatten()
                    .and_then(|fname| {
                        let bytes = self.node_text(fname);
                        fields
                            .iter()
                            .enumerate()
                            .find(|(_, f)| f.name.map(str::as_bytes) == Some(bytes))
                            .map(|(idx, f)| (idx as u32, f.ty))
                    })
            } else {
                None
            };
            let Some((fidx, fty)) = matched else {
                let span = self.node(arg_nid).span;
                let _ = self.problem(
                    ErrorCode::DataArguments,
                    span,
                    "a supplied field doesn't match the record",
                    Some("A record update names existing fields of the record, each at most once."),
                    None,
                );
                return InferValue::none();
            };
            if seen[fidx as usize] {
                let span = self.node(arg_nid).span;
                let _ = self.problem(
                    ErrorCode::DataArguments,
                    span,
                    "a supplied field doesn't match the record",
                    Some("A record update names existing fields of the record, each at most once."),
                    None,
                );
                return InferValue::none();
            }
            seen[fidx as usize] = true;
            selected.push((fidx, fty));
        }
        let mut out = self.graph(
            InferValue {
                ty: Some(base_ty),
                never: base.never,
                ..InferValue::default()
            },
            arg_count + 1,
        );
        if out.ty.is_none() {
            return out;
        }
        if let Some(gid) = out.graph {
            self.emitted[gid.index()].operands[0] = base.note;
        }
        let mut ranges = vec![
            NoteRange {
                first: None,
                last: None,
            };
            arg_count
        ];
        let mut never = base.never;
        let before = self.notes_tail;
        for pass in 0..2 {
            for (i, ch) in arg_children.iter().enumerate() {
                let Some(arg_nid) = *ch else {
                    return InferValue::none();
                };
                let Some(value_nid) = self.node(arg_nid).children.get(1).copied().flatten() else {
                    return InferValue::none();
                };
                if self.is_lambda_argument(value_nid) != (pass != 0) {
                    continue;
                }
                let (fidx, fty) = selected[i];
                let Some(wanted) = self.stdlib_field_term(fty) else {
                    return InferValue::none();
                };
                let previous = self.notes_tail;
                let mut v = self.infer_as(value_nid, Some(wanted), Some(ErrorCode::ArgumentType));
                if v.ty.is_none() {
                    return InferValue::none();
                }
                if let Some(tail) = self.notes_tail {
                    self.notes[tail.index()].field_index = Some(fidx);
                }
                if self.checked {
                    let supplied = self.graph(
                        InferValue {
                            ty: v.ty,
                            never: v.never,
                            ..InferValue::default()
                        },
                        1,
                    );
                    if supplied.ty.is_none() {
                        return supplied;
                    }
                    if let Some(sgid) = supplied.graph {
                        self.emitted[sgid.index()].field = Some(fidx);
                        self.emitted[sgid.index()].operands[0] = v.note;
                    }
                    if !self.record_syntax(arg_nid, supplied) {
                        return InferValue::none();
                    }
                    v.note = self.notes_tail;
                    if let Some(gid) = out.graph {
                        self.emitted[gid.index()].operands[i + 1] = v.note;
                    }
                }
                let first = match previous {
                    None => self.notes_head,
                    Some(prev) => self.notes[prev.index()].next,
                };
                ranges[i] = NoteRange {
                    first,
                    last: self.notes_tail,
                };
                never = never || v.never;
            }
        }
        self.order_notes(before, &ranges);
        out.never = never;
        out
    }

    pub(crate) fn ability_function(&mut self, receiver: InferValue, name: NodeId) -> InferValue {
        let Some(recv_ty) = receiver.ty else {
            return InferValue::none();
        };
        let nbytes = self.node_text(name);
        let text = nbytes == b"to_text";
        let json = nbytes == b"to_json";
        let result_term = if json {
            let Some(json_ty) = json_type(self.interfaces, self.signatures, "Json") else {
                let span = self.node(name).span;
                let _ = self.problem(
                    ErrorCode::ImportMissing,
                    span,
                    "to_json needs use Json",
                    Some("Bring the Json module into scope with use Json (reference 9.2, 10.3)."),
                    None,
                );
                return InferValue::none();
            };
            self.annotation(json_ty, None, 0)
        } else {
            self.native(if text { "Text" } else { "Ordering" }, 0)
        };
        let Some(res_term) = result_term else {
            return InferValue::none();
        };
        let arity = if text || json { 2 } else { 3 };
        let Some(fn_ty) = self.make_type(TermShape {
            kind: SourceTypeKind::Function,
            name: "fn".to_string(),
            module: None,
            owner: TypeOwner::None,
            arity,
        }) else {
            return InferValue::none();
        };
        if let Some(args) = self.terms[fn_ty.index()].arguments.as_mut() {
            args[0] = recv_ty;
            if !text && !json {
                args[1] = recv_ty;
            }
            args[arity - 1] = res_term;
        }
        let out = self.graph(InferValue::with_type(fn_ty), 0);
        if let Some(gid) = out.graph {
            self.emitted[gid.index()].native = Some(
                if json {
                    "to_json"
                } else if text {
                    "to_text"
                } else {
                    "compare"
                }
                .to_string(),
            );
        }
        out
    }

    pub(crate) fn member(&mut self, v: InferValue, name: NodeId, called: &mut bool) -> InferValue {
        *called = true;
        let Some(v_ty) = v.ty else {
            return v;
        };
        self.span = self.node(name).span;
        let ty = self.root(v_ty);
        debug_assert!(!self.terms[ty.index()].variable);

        let (ty_var, ty_kind, ty_module, ty_owner, ty_name, ty_arity) = {
            let t = &self.terms[ty.index()];
            (
                t.variable,
                t.shape.kind,
                t.shape.module,
                t.shape.owner,
                t.shape.name.clone(),
                t.shape.arity,
            )
        };

        let nbytes = self.node_text(name);
        if !ty_var && ty_kind == SourceTypeKind::Named && ty_module.is_none() {
            if let Some(data) = builtin_case_by_type(&ty_name)
                && data.cases == 1
                && !data.is_unnamed()
                && let Some(index) = data
                    .fields
                    .iter()
                    .position(|f| f.is_some_and(|n| n.as_bytes() == nbytes))
            {
                *called = false;
                let Some(part_ty) = self.builtin_part(data, ty, index as u32) else {
                    return InferValue::none();
                };
                let out = self.graph(
                    InferValue {
                        ty: Some(part_ty),
                        never: v.never,
                        ..InferValue::default()
                    },
                    1,
                );
                if let Some(gid) = out.graph {
                    let g = &mut self.emitted[gid.index()];
                    g.field = Some(index as u32);
                    g.native = data.fields[index].map(|field| format!("{ty_name}.{field}"));
                    g.operands[0] = v.note;
                }
                return out;
            }
            let module = if ty_name == "Sqlite.Database" {
                "Sqlite"
            } else if ty_name == "Files.File" {
                "Files"
            } else if ty_name == "Command.Process" {
                "Command"
            } else {
                ty_name.as_str()
            };
            if let Some(nat_id) = self.native_definition(module, name) {
                return self.native_identifier(nat_id);
            }
        }

        if !ty_var
            && ty_kind == SourceTypeKind::Named
            && let Some(owner_sym) = ty_owner.as_source()
            && self.interfaces.symbol(owner_sym).decl_kind == SyntaxKind::Actor
            && let Some(view) = self.services_view
        {
            let mut found_svc = None;
            for (i, svc) in view.services.iter().enumerate() {
                if !self.work() {
                    return InferValue::none();
                }
                if svc.actor_symbol == owner_sym {
                    found_svc = Some(i);
                    break;
                }
            }
            if let Some(svc_idx) = found_svc {
                let tool_count = view.services[svc_idx].tools.len();
                let svc_mod = view.services[svc_idx].module;
                for ti in 0..tool_count {
                    if !self.work() {
                        return InferValue::none();
                    }
                    let tool_name_nid = view.services[svc_idx].tools[ti].name;
                    let tool_bytes = self
                        .modules
                        .module(svc_mod)
                        .syntax
                        .tree
                        .node_text(tool_name_nid)
                        .unwrap_or(&[]);
                    if self.node_text(name) != tool_bytes {
                        continue;
                    }
                    let fn_idx = view.services[svc_idx].tools[ti].function;
                    let reply_kind = view.services[svc_idx].tools[ti].reply;
                    let sig_id = view.function_sigs[fn_idx.index()];
                    let Some(sig_ty_id) = self.signatures.functions[sig_id.index()].ty else {
                        return InferValue::none();
                    };
                    let sig_args = self.signatures.types.get(sig_ty_id).arguments.clone();
                    debug_assert!(sig_args.len() >= 3);
                    let fn_arity = sig_args.len() - 1;
                    let Some(fn_term) = self.make_type(TermShape {
                        kind: SourceTypeKind::Function,
                        name: "fn".to_string(),
                        module: None,
                        owner: TypeOwner::None,
                        arity: fn_arity,
                    }) else {
                        return InferValue::none();
                    };
                    if let Some(args) = self.terms[fn_term.index()].arguments.as_mut() {
                        args[0] = ty;
                    }
                    for k in 2..(sig_args.len() - 1) {
                        let Some(arg_t) = self.annotation(sig_args[k], None, 0) else {
                            return InferValue::none();
                        };
                        if let Some(args) = self.terms[fn_term.index()].arguments.as_mut() {
                            args[k - 1] = arg_t;
                        }
                    }
                    let raw_ret = sig_args[sig_args.len() - 1];
                    let reply_term = match reply_kind {
                        ServiceReply::ReadOnly => self.annotation(raw_ret, None, 0),
                        ServiceReply::Update => {
                            let r1 = self.signatures.types.get(raw_ret).arguments[1];
                            self.annotation(r1, None, 0)
                        }
                        ServiceReply::ResultUpdate => {
                            let res_args = self.signatures.types.get(raw_ret).arguments.clone();
                            let ok_pair_1 = self.signatures.types.get(res_args[0]).arguments[1];
                            let err_ty = res_args[1];
                            if let Some(rt) = self.native("Result", 2)
                                && let Some(a0) = self.annotation(ok_pair_1, None, 0)
                                && let Some(a1) = self.annotation(err_ty, None, 0)
                            {
                                if let Some(args) = self.terms[rt.index()].arguments.as_mut() {
                                    args[0] = a0;
                                    args[1] = a1;
                                }
                                Some(rt)
                            } else {
                                None
                            }
                        }
                    };
                    let Some(reply_t) = reply_term else {
                        return InferValue::none();
                    };
                    if let Some(args) = self.terms[fn_term.index()].arguments.as_mut() {
                        args[fn_arity - 1] = reply_t;
                    }
                    let out = self.graph(InferValue::with_type(fn_term), 0);
                    if let Some(gid) = out.graph {
                        let g = &mut self.emitted[gid.index()];
                        g.native = Some("Actor.call".to_string());
                        g.service = Some(CheckedServiceId(svc_idx as u32));
                        g.tool = Some(ti as u32);
                    }
                    return out;
                }
            }
        }

        let owner_sym_opt = if ty_var { None } else { ty_owner.as_source() };
        let data_id = owner_sym_opt.and_then(|s| self.data_type(s));
        let field_info = data_id.and_then(|did| {
            self.signatures.data[did.index()]
                .find_field(self.node_text(name))
                .map(|f| (f.index, f.ty))
        });
        let visible = data_id.is_some()
            && owner_sym_opt.is_some_and(|os| {
                ty_module == Some(self.enclosing.module) || self.interfaces.symbol(os).insides
            });

        if !ty_var
            && ty_kind == SourceTypeKind::Parameter
            && let Some(slot) = self
                .enclosing
                .type_parameters
                .iter()
                .position(|&tp| self.signatures.types.get(tp).name == ty_name)
            && let Some(req) = self.enclosing.requirements.get(slot)
        {
            let user_abilities = req.users.clone();
            let method_bytes = self.node_text(name);
            let mut matches: Vec<(SymRef, usize)> = Vec::new();
            for ab_sym in user_abilities {
                if let Some((_, ab_sig)) = self.signatures.ability_signature_by_symbol(ab_sym) {
                    for (midx, m) in ab_sig.methods.iter().enumerate() {
                        if m.name.as_bytes() == method_bytes
                            && m.params.first() == Some(&ab_sig.self_ty)
                        {
                            matches.push((ab_sym, midx));
                        }
                    }
                }
            }
            if matches.len() == 1 {
                return self.user_ability_method_value(matches[0].0, name);
            }
            if matches.len() > 1 {
                let s1 = self.interfaces.symbol(matches[1].0).name_span;
                let span = self.node(name).span;
                let _ = self.problem(
                    ErrorCode::NameClash,
                    span,
                    "more than one ability constraint defines this dot-call method",
                    Some("Use Ability.method(x) to pick which ability to call (reference 9.2)."),
                    Some(s1),
                );
                return InferValue::none();
            }
        }

        if (field_info.is_none() || !visible)
            && matches!(self.node_text(name), b"to_text" | b"compare" | b"to_json")
        {
            return self.ability_function(v, name);
        }

        if field_info.is_none() || !visible {
            let owner_mod = self.type_scope(ty);
            if self.failed {
                return InferValue::none();
            }
            let mut method_found = owner_mod.and_then(|m| self.find_symbol_in(m, name));
            let mut plausible = method_found.is_some_and(|(s, _)| {
                let sym = self.interfaces.symbol(s);
                sym.decl_kind == SyntaxKind::Fn
                    && (sym.module == self.enclosing.module || sym.exported)
            });
            if !plausible {
                method_found = self.definition(name, None);
                plausible = method_found
                    .is_some_and(|(s, _)| self.interfaces.symbol(s).decl_kind == SyntaxKind::Fn);
            }
            if plausible && let Some((mref, cnt)) = method_found {
                let Some(selected) = self.select_overload(mref, cnt, ty) else {
                    return InferValue::none();
                };
                return self.declared_function(selected);
            }
        }

        let Some(owner_sym) = owner_sym_opt else {
            let habit = self.length_habit(name);
            let span = self.node(name).span;
            let _ = self.problem(
                ErrorCode::NameUnknown,
                span,
                "no visible function has this dot-call name",
                Some(habit.unwrap_or(
                    "A dot call looks in the type's module, then among the names in scope \
                     (reference 5.4).",
                )),
                None,
            );
            return InferValue::none();
        };

        if self.interfaces.symbol(owner_sym).decl_kind == SyntaxKind::Actor {
            let span = self.node(name).span;
            let decl_span = self.interfaces.symbol(owner_sym).name_span;
            let _ = self.problem(
                ErrorCode::NameUnknown,
                span,
                "the actor declares no such call",
                Some(
                    "Actor dot calls invoke handlers listed in the actor's calls clause, or \
                     visible functions taking the actor handle first (reference 11.7).",
                ),
                Some(decl_span),
            );
            return InferValue::none();
        }

        if !self.visible_data(owner_sym) {
            return InferValue::none();
        }
        let Some((field_idx, field_ty_id)) = field_info else {
            let span = self.node(name).span;
            let decl_span = self.interfaces.symbol(owner_sym).name_span;
            let _ = self.problem(
                ErrorCode::FieldMissing,
                span,
                "the record has no such field",
                Some("A struct declares named fields, each with a type (reference 4.1)."),
                Some(decl_span),
            );
            return InferValue::none();
        };
        *called = false;
        let Some(did) = data_id else {
            return InferValue::none();
        };
        let data_ty_id = self.signatures.data[did.index()].ty;
        let owner_arg_types = self.signatures.types.get(data_ty_id).arguments.clone();
        let mut parameters = [None; MO_LIMIT_TYPE_PARAMETERS as usize];
        for (i, &param_ty) in owner_arg_types.iter().enumerate().take(ty_arity) {
            let slot = self
                .signatures
                .types
                .get(param_ty)
                .param_slot()
                .unwrap_or(i);
            let Some(arg_t) = self.argument(ty, i) else {
                return InferValue::none();
            };
            parameters[slot] = Some(arg_t);
            if self.failed {
                return InferValue::none();
            }
        }
        let Some(projected_ty) = self.annotation(field_ty_id, Some(&mut parameters), 0) else {
            return InferValue::none();
        };
        let out = self.graph(
            InferValue {
                ty: Some(projected_ty),
                field_index: Some(field_idx),
                never: v.never,
                ..InferValue::default()
            },
            1,
        );
        if let Some(gid) = out.graph {
            let g = &mut self.emitted[gid.index()];
            g.field = Some(field_idx);
            g.operands[0] = v.note;
            g.generic = Some(data_ty_id);
            g.instantiated = Some(ty);
        }
        out
    }

    pub(crate) fn receiver_only(&mut self, ty: TermId) -> bool {
        let r = self.root(ty);
        let t = &self.terms[r.index()];
        !t.variable && t.shape.kind == SourceTypeKind::Function && t.shape.arity == 2
    }

    pub(crate) fn allows_empty_dot_parens(&self, resolved: &InferValue) -> bool {
        let Some(gid) = resolved.graph else {
            return false;
        };
        matches!(
            self.emitted[gid.index()].native.as_deref(),
            Some("Network.recorded_calls" | "Sqlite.stats" | "Sqlite.reset_stats" | "Command.kill")
        )
    }

    pub(crate) fn empty_dot_call(&mut self, site: NodeId) -> bool {
        let span = self.node(site).span;
        let _ = self.problem(
            ErrorCode::DotCallParentheses,
            span,
            "write x.f, not x.f()",
            Some("x.f, with no other arguments, calls f(x) (reference 5.4)."),
            None,
        );
        if let Some(err) = self.error.as_mut()
            && err.code == ErrorCode::DotCallParentheses
            && err.primary.span.start == span.start
        {
            err.fixes.push(Fix::new(
                Some("remove the parentheses".into()),
                vec![Edit::new(span, "")],
            ));
        }
        false
    }

    pub(crate) fn field_value(
        &mut self,
        receiver: InferValue,
        name: NodeId,
        syntax: NodeId,
        site: Option<NodeId>,
        called: &mut bool,
    ) -> InferValue {
        let Some(recv_ty) = receiver.ty else {
            return receiver;
        };
        let args = site.and_then(|s| self.node(s).children.first().copied().flatten());
        let r = self.root(recv_ty);
        if self.terms[r.index()].variable {
            *called = true;
            let arg_children = args
                .map(|a| self.node(a).children.clone())
                .unwrap_or_default();
            let count = arg_children.len();
            let mut out = self.deferred_function(name, None, count);
            if out.ty.is_none() {
                return out;
            }
            if !self.charge_arena(count, 64) {
                return InferValue::none();
            }
            let Some(did) = out.dispatch else {
                return InferValue::none();
            };
            {
                let d = &mut self.dispatches[did.index()];
                d.syntax = Some(syntax);
                d.call = site;
                d.arguments = args;
                d.receiver = receiver.clone();
            }
            out.never = receiver.never;
            let mut inputs = Vec::with_capacity(count);
            for ch in &arg_children {
                let Some(arg_nid) = *ch else {
                    return InferValue::none();
                };
                if self.node(arg_nid).kind == SyntaxKind::NamedArg {
                    let span = self.node(arg_nid).span;
                    let _ = self.problem(
                        ErrorCode::CallArguments,
                        span,
                        "a function is called with named fields",
                        Some("Arguments are passed by position (reference 5.2)."),
                        None,
                    );
                    return InferValue::none();
                }
                let inp = self.infer_expression(arg_nid, None);
                if inp.ty.is_none() {
                    return InferValue::none();
                }
                out.never = out.never || inp.never;
                inputs.push(inp);
            }
            self.dispatches[did.index()].inputs = inputs;
            return out;
        }
        let mut resolved = self.member(receiver.clone(), name, called);
        let Some(res_ty) = resolved.ty else {
            let shape = &self.terms[r.index()].shape;
            let span = self.node(name).span;
            let edit_span = match self.node_text(name) {
                b"length" if site.is_none() => Some(span),
                b"len" if args.is_some_and(|args| self.node(args).children.is_empty()) => site
                    .map(|site| self.node(site).span)
                    .filter(|call| call.len() == 2)
                    .map(|call| mo_base::Span::new(span.file, span.start, call.end)),
                _ => None,
            };
            if shape.owner == crate::types::TypeOwner::None
                && matches!(shape.name.as_str(), "List" | "Map" | "Set" | "Bytes")
                && let Some(edit) = edit_span
                && let Some(error) = &mut self.error
                && error.code == ErrorCode::NameUnknown
                && error.primary.span == span
            {
                error.fixes.push(Fix::new(
                    Some("use size for this collection".into()),
                    vec![Edit::new(edit, "size")],
                ));
            }
            return resolved;
        };
        if !*called {
            return resolved;
        }
        if let (Some(args_nid), Some(site_nid)) = (args, site)
            && self.node(args_nid).children.is_empty()
            && self.receiver_only(res_ty)
            && !self.allows_empty_dot_parens(&resolved)
            && !self.empty_dot_call(site_nid)
        {
            return InferValue::none();
        }
        if self.checked && (resolved.symbol.is_some() || resolved.user_ability.is_some()) {
            if !self.record_syntax(name, resolved.clone()) {
                return InferValue::none();
            }
            resolved.note = self.notes_tail;
        }
        self.infer_call(resolved, args, Some(&receiver))
    }

    fn resolve_actor_type_arg(&mut self, arg: NodeId) -> Option<SymRef> {
        let n = self.node(arg);
        if n.kind == SyntaxKind::CapName {
            return self.definition(arg, None).map(|(s, _)| s);
        }
        if n.kind == SyntaxKind::Qualified {
            let p = n.children.first().copied().flatten()?;
            let c = n.children.get(1).copied().flatten()?;
            return self.definition(c, Some(p)).map(|(s, _)| s);
        }
        if n.kind == SyntaxKind::Postfix
            && n.children.len() == 2
            && let Some(c0) = n.children[0]
            && let Some(c1) = n.children[1]
            && self.node(c0).kind == SyntaxKind::CapName
            && self.node(c1).kind == SyntaxKind::Qualified
        {
            let inner = self.node(c1).children.first().copied().flatten()?;
            return self.definition(inner, Some(c0)).map(|(s, _)| s);
        }
        None
    }

    pub(crate) fn actor_call(&mut self, name: NodeId, args: Option<NodeId>) -> InferValue {
        const OPS: [(&str, &str); 7] = [
            ("start", "Actor.start"),
            ("start_at", "Actor.start_at"),
            ("send", "Actor.send"),
            ("advance", "Actor.advance"),
            ("crash", "Actor.crash"),
            ("restart", "Actor.restart"),
            ("state", "Actor.state"),
        ];
        let nbytes = self.node_text(name);
        let Some(op) = OPS.iter().position(|(m, _)| m.as_bytes() == nbytes) else {
            let span = self.node(name).span;
            let _ = self.problem(
                ErrorCode::NameUnknown,
                span,
                UNKNOWN_MEMBER_MSG,
                Some(
                    "Actor's operations are start, start_at, send, state, advance, crash and \
                     restart (reference 11.7).",
                ),
                None,
            );
            return InferValue::none();
        };
        let Some(args_nid) = args else {
            let span = self.node(name).span;
            let _ = self.problem(
                ErrorCode::CallArguments,
                span,
                "an Actor operation needs a direct call",
                Some(
                    "Actor operations are not values; call one directly, as in \
                     Actor.start(RateLimiter) (reference 11.7).",
                ),
                None,
            );
            return InferValue::none();
        };
        if op != 2 && !self.spec {
            let span = self.node(name).span;
            let _ = self.problem(
                ErrorCode::FakeOutsideSpec,
                span,
                "a fake capability is made only in a test, example or promise",
                Some(
                    "Actor test controls (start, start_at, state, advance, crash, restart) are \
                     allowed only in tests, examples and promises (reference 11.7, 12.4).",
                ),
                None,
            );
            return InferValue::none();
        }
        let arg_children = self.node(args_nid).children.clone();
        let arg_count = arg_children.len();

        if op == 0 || op == 1 {
            let expected_argc = if op == 0 { 1 } else { 2 };
            if arg_count != expected_argc {
                let span = self.node(args_nid).span;
                let _ = self.problem(
                    ErrorCode::CallArguments,
                    span,
                    "an Actor call's arguments don't match its parameters",
                    Some(if op == 0 {
                        "Actor.start takes an actor type name."
                    } else {
                        "Actor.start_at takes an actor type name and a start Time."
                    }),
                    None,
                );
                return InferValue::none();
            }
            let Some(a0) = arg_children[0] else {
                return InferValue::none();
            };
            let actor_sym = self.resolve_actor_type_arg(a0);
            if self.failed {
                return InferValue::none();
            }
            let mut service_index = None;
            if let (Some(asym), Some(view)) = (actor_sym, self.services_view)
                && self.interfaces.symbol(asym).decl_kind == SyntaxKind::Actor
            {
                for (i, svc) in view.services.iter().enumerate() {
                    if !self.work() {
                        return InferValue::none();
                    }
                    if svc.actor_symbol == asym {
                        service_index = Some(i);
                        break;
                    }
                }
            }
            let (Some(svc_idx), Some(asym)) = (service_index, actor_sym) else {
                let span = self.node(a0).span;
                let _ = self.problem(
                    ErrorCode::ActorBlock,
                    span,
                    "Actor.start must name a visible actor type",
                    Some(
                        "Write Actor.start(RateLimiter) or Actor.start(Mod.RateLimiter) naming an \
                         actor declared in scope (reference 11.7).",
                    ),
                    None,
                );
                return InferValue::none();
            };
            let nom_ty = self
                .signatures
                .nominal_signature_by_symbol(asym)
                .map(|(_, n)| n.ty);
            let Some(nom_ty_id) = nom_ty else {
                return InferValue::none();
            };
            let Some(actor_term) = self.annotation(nom_ty_id, None, 0) else {
                return InferValue::none();
            };
            let emit_argc = if op == 0 { 0 } else { 1 };
            let mut out = self.graph(InferValue::with_type(actor_term), emit_argc);
            if out.ty.is_none() {
                return out;
            }
            if let Some(gid) = out.graph {
                self.emitted[gid.index()].native = Some(OPS[op].1.to_string());
                self.emitted[gid.index()].service = Some(CheckedServiceId(svc_idx as u32));
            }
            if op == 1 {
                let Some(a1) = arg_children[1] else {
                    return InferValue::none();
                };
                let Some(time_ty) = self.native("Time", 0) else {
                    return InferValue::none();
                };
                let tval = self.infer_as(a1, Some(time_ty), Some(ErrorCode::ArgumentType));
                if tval.ty.is_none() {
                    return InferValue::none();
                }
                if let Some(gid) = out.graph {
                    self.emitted[gid.index()].operands[0] = tval.note;
                }
                out.never = tval.never;
            }
            return out;
        }

        if (op == 2 && arg_count < 2)
            || (op == 3 && arg_count != 2)
            || ((op == 4 || op == 5 || op == 6) && arg_count != 1)
        {
            let span = self.node(args_nid).span;
            let reason = match op {
                2 => "Actor.send takes the actor handle, ActorType.call, and the call's arguments.",
                3 => "Actor.advance takes the actor handle and a Duration.",
                6 => "Actor.state takes only the actor handle.",
                _ => "Actor.crash and Actor.restart take only the actor handle.",
            };
            let _ = self.problem(
                ErrorCode::CallArguments,
                span,
                "an Actor call's arguments don't match its parameters",
                Some(reason),
                None,
            );
            return InferValue::none();
        }
        let Some(a0) = arg_children[0] else {
            return InferValue::none();
        };
        let handle = self.infer_expression(a0, None);
        let Some(h_ty) = handle.ty else {
            return InferValue::none();
        };
        let hroot = self.root(h_ty);
        let h_owner = {
            let t = &self.terms[hroot.index()];
            if !t.variable && t.shape.kind == SourceTypeKind::Named {
                t.shape.owner.as_source()
            } else {
                None
            }
        };
        let mut service_index = None;
        if let (Some(hos), Some(view)) = (h_owner, self.services_view)
            && self.interfaces.symbol(hos).decl_kind == SyntaxKind::Actor
        {
            for (i, svc) in view.services.iter().enumerate() {
                if !self.work() {
                    return InferValue::none();
                }
                if svc.actor_symbol == hos {
                    service_index = Some(i);
                    break;
                }
            }
        }
        let Some(svc_idx) = service_index else {
            let span = self.node(a0).span;
            let _ = self.problem(
                ErrorCode::ArgumentType,
                span,
                "Actor operations require an actor handle as the first argument",
                Some("Pass a value whose type is a declared actor (reference 11.7)."),
                None,
            );
            return InferValue::none();
        };

        if op == 6 {
            let Some(view) = self.services_view else {
                return InferValue::none();
            };
            let svc_state_src = view.services[svc_idx].state;
            let Some(state_term) = self.annotation(svc_state_src, None, 0) else {
                return InferValue::none();
            };
            let Some(sim_err) = self.native("SimulationError", 0) else {
                return InferValue::none();
            };
            let Some(res_term) = self.native("Result", 2) else {
                return InferValue::none();
            };
            if let Some(args_mut) = self.terms[res_term.index()].arguments.as_mut() {
                args_mut[0] = state_term;
                args_mut[1] = sim_err;
            }
            let out = self.graph(
                InferValue {
                    ty: Some(res_term),
                    never: handle.never,
                    ..InferValue::default()
                },
                1,
            );
            if let Some(gid) = out.graph {
                let g = &mut self.emitted[gid.index()];
                g.native = Some("Actor.state".to_string());
                g.service = Some(CheckedServiceId(svc_idx as u32));
                g.operands[0] = handle.note;
            }
            return out;
        }

        if op != 2 {
            let Some(unit_ty) = self.native("Unit", 0) else {
                return InferValue::none();
            };
            let emit_argc = if op == 3 { 2 } else { 1 };
            let mut out = self.graph(
                InferValue {
                    ty: Some(unit_ty),
                    never: handle.never,
                    ..InferValue::default()
                },
                emit_argc,
            );
            if out.ty.is_none() {
                return out;
            }
            if let Some(gid) = out.graph {
                let g = &mut self.emitted[gid.index()];
                g.native = Some(OPS[op].1.to_string());
                g.service = Some(CheckedServiceId(svc_idx as u32));
                g.operands[0] = handle.note;
            }
            if op == 3 {
                let Some(a1) = arg_children[1] else {
                    return InferValue::none();
                };
                let Some(dur_ty) = self.native("Duration", 0) else {
                    return InferValue::none();
                };
                let dval = self.infer_as(a1, Some(dur_ty), Some(ErrorCode::ArgumentType));
                if dval.ty.is_none() {
                    return InferValue::none();
                }
                if let Some(gid) = out.graph {
                    self.emitted[gid.index()].operands[1] = dval.note;
                }
                out.never = out.never || dval.never;
            }
            return out;
        }

        let Some(sel) = arg_children[1] else {
            return InferValue::none();
        };
        let (prefix, call_name) = {
            let sn = self.node(sel);
            if sn.children.len() == 2
                && matches!(sn.kind, SyntaxKind::FieldAccess | SyntaxKind::Qualified)
            {
                (sn.children[0], sn.children[1])
            } else if sn.kind == SyntaxKind::Postfix
                && sn.children.len() == 2
                && let Some(c1) = sn.children[1]
                && matches!(
                    self.node(c1).kind,
                    SyntaxKind::FieldAccess | SyntaxKind::Qualified
                )
            {
                (
                    sn.children[0],
                    self.node(c1).children.first().copied().flatten(),
                )
            } else {
                (None, None)
            }
        };
        let Some(view) = self.services_view else {
            return InferValue::none();
        };
        let svc_mod = view.services[svc_idx].module;
        let actor_sym = view.services[svc_idx].actor_symbol;
        let mut prefix_matches = false;
        if let Some(pnid) = prefix {
            let pkind = self.node(pnid).kind;
            if pkind == SyntaxKind::CapName {
                let own_mod = self.enclosing.module;
                let own_scope = self.interfaces.scope(own_mod);
                let pbytes = self.node_text(pnid);
                let current_mod = own_mod == svc_mod
                    && (own_scope.name.as_deref().map(str::as_bytes) == Some(pbytes)
                        || self
                            .modules
                            .module(own_mod)
                            .syntax
                            .header
                            .as_ref()
                            .map(|h| h.path)
                            .is_some_and(|hp| {
                                let hn = self.node(hp);
                                hn.children.len() == 1
                                    && hn.children[0].is_some_and(|c0| self.node_text(c0) == pbytes)
                            }));
                let same_actor_name = svc_mod == own_mod
                    && self.interfaces.symbol(actor_sym).name.as_bytes() == pbytes;
                if current_mod || same_actor_name {
                    prefix_matches = true;
                } else {
                    let (mod_target, alias) = self.prefix_module(pnid);
                    if mod_target == Some(svc_mod) {
                        if !self.use_alias(alias, pnid) {
                            return InferValue::none();
                        }
                        prefix_matches = true;
                    } else {
                        let def = self.definition(pnid, None);
                        if self.failed {
                            return InferValue::none();
                        }
                        if def.map(|(s, _)| s) == Some(actor_sym) {
                            prefix_matches = true;
                        }
                    }
                }
            } else if pkind == SyntaxKind::Qualified
                || (pkind == SyntaxKind::Postfix
                    && self.node(pnid).children.len() == 2
                    && self.node(pnid).children[0]
                        .is_some_and(|c0| self.node(c0).kind == SyntaxKind::CapName)
                    && self.node(pnid).children[1]
                        .is_some_and(|c1| self.node(c1).kind == SyntaxKind::Qualified))
            {
                let sym = self.resolve_actor_type_arg(pnid);
                if self.failed {
                    return InferValue::none();
                }
                if sym == Some(actor_sym) {
                    prefix_matches = true;
                }
            }
        }

        let mut tool_index = None;
        let mut sig_args_opt: Option<Vec<TypeId>> = None;
        let mut reply_kind = ServiceReply::ReadOnly;
        if prefix_matches && let Some(cnid) = call_name {
            let tool_count = view.services[svc_idx].tools.len();
            for ti in 0..tool_count {
                if !self.work() {
                    return InferValue::none();
                }
                let cand_nid = view.services[svc_idx].tools[ti].name;
                let cand_bytes = self
                    .modules
                    .module(svc_mod)
                    .syntax
                    .tree
                    .node_text(cand_nid)
                    .unwrap_or(&[]);
                if self.node_text(cnid) == cand_bytes {
                    tool_index = Some(ti);
                    let fn_id = view.services[svc_idx].tools[ti].function;
                    reply_kind = view.services[svc_idx].tools[ti].reply;
                    let sig_id = view.function_sigs[fn_id.index()];
                    if let Some(sig_ty) = self.signatures.functions[sig_id.index()].ty {
                        sig_args_opt = Some(self.signatures.types.get(sig_ty).arguments.clone());
                    }
                    break;
                }
            }
        }
        let (Some(tidx), Some(sig_args)) = (tool_index, sig_args_opt) else {
            let span = self.node(sel).span;
            let _ = self.problem(
                ErrorCode::ActorBlock,
                span,
                "Actor.send must name one of the actor's calls",
                Some(
                    "Write ActorType.call_name or Module.call_name matching the handle's actor \
                     type (reference 11.7).",
                ),
                None,
            );
            return InferValue::none();
        };
        let expected_total = sig_args.len() - 1;
        if arg_count != expected_total {
            let span = self.node(args_nid).span;
            let _ = self.problem(
                ErrorCode::CallArguments,
                span,
                "an Actor.send call's arguments don't match its parameters",
                Some(
                    "Actor.send takes the handle, ActorType.call, then the call's arguments after \
                     State and Time.",
                ),
                None,
            );
            return InferValue::none();
        }
        let raw_ret = sig_args[sig_args.len() - 1];
        let proj_reply = match reply_kind {
            ServiceReply::ReadOnly => self.annotation(raw_ret, None, 0),
            ServiceReply::Update => {
                let r1 = self.signatures.types.get(raw_ret).arguments[1];
                self.annotation(r1, None, 0)
            }
            ServiceReply::ResultUpdate => {
                let res_args = self.signatures.types.get(raw_ret).arguments.clone();
                let ok_pair_1 = self.signatures.types.get(res_args[0]).arguments[1];
                let err_ty = res_args[1];
                if let Some(rt) = self.native("Result", 2)
                    && let Some(a0) = self.annotation(ok_pair_1, None, 0)
                    && let Some(a1) = self.annotation(err_ty, None, 0)
                {
                    if let Some(args_mut) = self.terms[rt.index()].arguments.as_mut() {
                        args_mut[0] = a0;
                        args_mut[1] = a1;
                    }
                    Some(rt)
                } else {
                    None
                }
            }
        };
        let Some(proj_t) = proj_reply else {
            return InferValue::none();
        };
        let Some(res_term) = self.native("Result", 2) else {
            return InferValue::none();
        };
        let Some(sim_err) = self.native("SimulationError", 0) else {
            return InferValue::none();
        };
        if let Some(args_mut) = self.terms[res_term.index()].arguments.as_mut() {
            args_mut[0] = proj_t;
            args_mut[1] = sim_err;
        }
        let emit_argc = expected_total - 1;
        let mut out = self.graph(
            InferValue {
                ty: Some(res_term),
                never: handle.never,
                ..InferValue::default()
            },
            emit_argc,
        );
        if out.ty.is_none() {
            return out;
        }
        if let Some(gid) = out.graph {
            let g = &mut self.emitted[gid.index()];
            g.native = Some("Actor.send".to_string());
            g.service = Some(CheckedServiceId(svc_idx as u32));
            g.tool = Some(tidx as u32);
            g.operands[0] = handle.note;
        }
        for i in 2..expected_total {
            let Some(anid) = arg_children[i] else {
                return InferValue::none();
            };
            let Some(wanted) = self.annotation(sig_args[i], None, 0) else {
                return InferValue::none();
            };
            let aval = self.infer_as(anid, Some(wanted), Some(ErrorCode::ArgumentType));
            if aval.ty.is_none() {
                return InferValue::none();
            }
            if let Some(gid) = out.graph {
                self.emitted[gid.index()].operands[i - 1] = aval.note;
            }
            out.never = out.never || aval.never;
        }
        out
    }

    pub(crate) fn infer_sequence(&mut self, node: NodeId, expected: Option<TermId>) -> InferValue {
        let children = self.node(node).children.clone();
        let Some(unit_ty) = self.native("Unit", 0) else {
            return InferValue::none();
        };
        let mut last = InferValue::with_type(unit_ty);
        let emitted = self.graph(last.clone(), children.len());
        if emitted.ty.is_none() {
            return InferValue::none();
        }
        let mut never = false;
        let mut incomplete = false;
        for (i, ch) in children.iter().enumerate() {
            let Some(stmt_nid) = *ch else {
                return InferValue::none();
            };
            let step_expected = if i + 1 == children.len() && !never {
                expected
            } else {
                None
            };
            last = self.infer_as(stmt_nid, step_expected, self.node_expectation);
            if last.ty.is_none() {
                if !self.signatures.ide_mode
                    || self.fatal
                    || self
                        .constants
                        .as_ref()
                        .is_some_and(|ctx| ctx.pending.is_some())
                {
                    return InferValue::none();
                }
                self.failed = false;
                incomplete = true;
                continue;
            }
            if let Some(gid) = emitted.graph {
                self.emitted[gid.index()].operands[i] = last.note;
            }
            never = never || last.never;
            if i + 1 != children.len() {
                if last.never
                    && let Some(ty) = last.ty
                {
                    let root = self.root(ty);
                    if self.terms[root.index()].variable
                        && let Some(u) = self.native("Unit", 0)
                        && !self.unify(ty, u, 0)
                    {
                        return InferValue::none();
                    }
                }
                if let Some(tail) = self.notes_tail {
                    self.notes[tail.index()].discarded = !last.never;
                }
            }
        }
        if incomplete {
            return InferValue::none();
        }
        last.never = never;
        last.graph = emitted.graph;
        last
    }

    pub(crate) fn infer_call(
        &mut self,
        callee: InferValue,
        args: Option<NodeId>,
        receiver: Option<&InferValue>,
    ) -> InferValue {
        let Some(callee_ty) = callee.ty else {
            return InferValue::none();
        };
        let arg_children = args
            .map(|a| self.node(a).children.clone())
            .unwrap_or_default();
        let count = arg_children.len();
        let mut t = self.root(callee_ty);
        if self.terms[t.index()].variable {
            let Some(fn_ty) = self.make_type(TermShape {
                kind: SourceTypeKind::Function,
                name: "fn".to_string(),
                module: None,
                owner: TypeOwner::None,
                arity: count + 1,
            }) else {
                return InferValue::none();
            };
            for i in 0..=count {
                let Some(f) = self.fresh(0) else {
                    return InferValue::none();
                };
                if let Some(args_mut) = self.terms[fn_ty.index()].arguments.as_mut() {
                    args_mut[i] = f;
                }
            }
            if !self.unify(t, fn_ty, 0) {
                return InferValue::none();
            }
            t = self.root(fn_ty);
        }
        if self.terms[t.index()].shape.kind != SourceTypeKind::Function {
            if let Some(binding_ref) = callee.binding
                && let Some(bnid) = binding_ref.node_id()
                && let Some((sym_ref, _)) = self.definition(bnid, None)
                && self.interfaces.symbol(sym_ref).decl_kind == SyntaxKind::Fn
            {
                let prev_span = binding_ref.span(self.tree());
                let _ = self.problem(
                    ErrorCode::BindRepeated,
                    self.span,
                    "a name means both a local and a module function",
                    Some(
                        "A function can't refer to a module function by a name it uses for a \
                         local (reference 6.1).",
                    ),
                    Some(prev_span),
                );
                return InferValue::none();
            }
            let Some(fn_dummy) = self.make_type(TermShape {
                kind: SourceTypeKind::Function,
                name: "fn".to_string(),
                module: None,
                owner: TypeOwner::None,
                arity: 0,
            }) else {
                return InferValue::none();
            };
            let _ = self.unify_as(t, fn_dummy, Some(ErrorCode::NotFunction));
            return InferValue::none();
        }
        let offset = usize::from(receiver.is_some());
        let fn_arity = self.terms[t.index()].shape.arity;
        if fn_arity != count + offset + 1 {
            let span = match args {
                Some(a) => {
                    let s = self.node(a).span;
                    if s.start == s.end { self.span } else { s }
                }
                None => self.span,
            };
            let _ = self.problem(
                ErrorCode::CallArguments,
                span,
                "a call's arguments don't match its parameters",
                Some(
                    "A function has no default or optional parameters; pass every argument by \
                     position (reference 5.2).",
                ),
                None,
            );
            return InferValue::none();
        }
        let mut never = callee.never;
        if let Some(recv) = receiver {
            let Some(recv_ty) = recv.ty else {
                return InferValue::none();
            };
            let Some(p0) = self.argument(t, 0) else {
                return InferValue::none();
            };
            if !self.unify_as(recv_ty, p0, Some(ErrorCode::ArgumentType)) {
                return InferValue::none();
            }
            never = never || recv.never;
        }
        for ch in &arg_children {
            let Some(anid) = *ch else {
                return InferValue::none();
            };
            if self.node(anid).kind == SyntaxKind::NamedArg {
                let span = self.node(anid).span;
                let _ = self.problem(
                    ErrorCode::CallArguments,
                    span,
                    "a function is called with named fields",
                    Some(
                        "Arguments are passed by position; only records and cases are built with \
                         named fields (reference 5.2).",
                    ),
                    None,
                );
                return InferValue::none();
            }
        }
        if !self.charge_arena(count, 16) {
            return InferValue::none();
        }
        let mut ranges = vec![
            NoteRange {
                first: None,
                last: None,
            };
            count
        ];
        let mut result = InferValue::none();
        let declared_dot = receiver.is_some() && callee.note.is_some();
        if self.checked {
            let extra = usize::from(declared_dot);
            let Some(ret_ty) = self.argument(t, fn_arity - 1) else {
                return InferValue::none();
            };
            result = self.graph(InferValue::with_type(ret_ty), count + 1 + extra);
            if result.ty.is_none() {
                return result;
            }
            let callee_emitted = callee.graph.map(|cg| self.emitted[cg.index()].clone());
            if let Some(gid) = result.graph {
                let g = &mut self.emitted[gid.index()];
                g.operands[0] = if receiver.is_none() || declared_dot {
                    callee.note
                } else {
                    receiver.and_then(|r| r.note)
                };
                if declared_dot {
                    g.operands[1] = receiver.and_then(|r| r.note);
                }
                g.symbol = callee.symbol;
                if let Some(ce) = callee_emitted {
                    g.native = ce.native;
                    g.service = ce.service;
                    g.tool = ce.tool;
                    g.function_type = ce.function_type;
                    g.type_parameters = ce.type_parameters;
                    g.requirements = ce.requirements;
                    g.parameters = ce.parameters;
                    g.user_ability = ce.user_ability;
                    g.json_decode = ce.json_decode;
                }
                if receiver.is_some() {
                    g.receiver_slot = Some(extra);
                }
            }
        }
        result.json_decode = callee.json_decode;
        let before = self.notes_tail;
        for pass in 0..2 {
            for (i, ch) in arg_children.iter().enumerate() {
                let Some(anid) = *ch else {
                    return InferValue::none();
                };
                if self.is_lambda_argument(anid) != (pass != 0) {
                    continue;
                }
                let previous = self.notes_tail;
                let Some(param_ty) = self.argument(t, i + offset) else {
                    return InferValue::none();
                };
                let arg = self.infer_as(anid, Some(param_ty), Some(ErrorCode::ArgumentType));
                if arg.ty.is_none() {
                    return InferValue::none();
                }
                let first = match previous {
                    None => self.notes_head,
                    Some(prev) => self.notes[prev.index()].next,
                };
                ranges[i] = NoteRange {
                    first,
                    last: self.notes_tail,
                };
                if let Some(gid) = result.graph {
                    let slot = i + if declared_dot { 2 } else { 1 };
                    self.emitted[gid.index()].operands[slot] = arg.note;
                }
                never = never || arg.never;
            }
        }
        self.order_notes(before, &ranges);
        if !self.checked {
            result.ty = self.argument(t, fn_arity - 1);
        }
        result.callee = callee.note;
        result.never = never;
        result
    }

    pub(crate) fn type_application(&mut self, callee: InferValue, args: NodeId) -> InferValue {
        if callee.ty.is_none() {
            return InferValue::none();
        }
        let Some(_fn_ty_id) = callee
            .function_type
            .filter(|_| !callee.parameters.is_empty())
        else {
            let span = self.node(args).span;
            let _ = self.problem(
                ErrorCode::TypeArguments,
                span,
                "this function doesn't take type arguments",
                Some(
                    "Bracketed type arguments instantiate a generic function's type parameters, \
                     as in Json.decode[User](text) (reference 5.5).",
                ),
                None,
            );
            return InferValue::none();
        };
        let expected_count = callee.parameters.len();
        let arg_children = self.node(args).children.clone();
        if expected_count != arg_children.len() {
            let span = self.node(args).span;
            let _ = self.problem(
                ErrorCode::TypeArguments,
                span,
                "a function's type arguments don't match its type parameters",
                Some(
                    "Pass one type argument for each type parameter of the generic function \
                     (reference 5.5).",
                ),
                None,
            );
            return InferValue::none();
        }
        for (i, ch) in arg_children.iter().enumerate() {
            let Some(arg_nid) = *ch else {
                return InferValue::none();
            };
            let mut local_diags = DiagBag::new();
            let resolved = resolve_expression_type_in(
                self.modules,
                self.interfaces,
                self.signatures,
                self.enclosing.module,
                self.enclosing.func_sig_id,
                arg_nid,
                &mut local_diags,
            );
            if resolved.is_none() || local_diags.has_any() {
                if let Some(d) = local_diags.items().first() {
                    if d.code.number() >= 1000 {
                        self.fatal = true;
                    }
                    let msg = d.message.as_str_lossy().into_owned();
                    let rsn = d.reason.as_ref().map(|r| r.as_str_lossy().into_owned());
                    let _ = self.problem(d.code, d.primary.span, msg, rsn.as_deref(), None);
                } else {
                    let span = self.node(arg_nid).span;
                    self.fatal = true;
                    let _ = self.problem(
                        ErrorCode::CheckNoMemory,
                        span,
                        "the checking arena has no room",
                        None,
                        None,
                    );
                }
                return InferValue::none();
            }
            let Some(resolved_ty) = resolved else {
                return InferValue::none();
            };
            let Some(term) = self.annotation(resolved_ty, None, 0) else {
                return InferValue::none();
            };
            if let Err(err) = self.check_type_abilities(resolved_ty) {
                let span = self.node(arg_nid).span;
                let _ = self.problem(err.code, span, err.message, err.reason, None);
                return InferValue::none();
            }
            if !self.unify(callee.parameters[i], term, 0) {
                return InferValue::none();
            }
        }
        callee
    }

    pub(crate) fn infer_binary(
        &mut self,
        op: TokenKind,
        a: InferValue,
        right: NodeId,
        expected: Option<TermId>,
    ) -> InferValue {
        let Some(a_ty) = a.ty else {
            return InferValue::none();
        };
        let logical = matches!(op, TokenKind::And | TokenKind::Or | TokenKind::Implies);
        let comparison = matches!(
            op,
            TokenKind::Eq
                | TokenKind::Ne
                | TokenKind::Lt
                | TokenKind::Le
                | TokenKind::Gt
                | TokenKind::Ge
        );
        let a_root = self.root(a_ty);
        if op == TokenKind::Or && self.terms[a_root.index()].variable {
            let span = self.span;
            let control_exit = matches!(
                self.node(right).kind,
                SyntaxKind::Return | SyntaxKind::Break | SyntaxKind::Continue | SyntaxKind::Stop
            );
            let fallback_expected = if control_exit && expected.is_none() {
                match self.fresh(0) {
                    Some(f) => Some(f),
                    None => return InferValue::none(),
                }
            } else {
                expected
            };
            let fallback = self.infer_expression(right, fallback_expected);
            let Some(fb_ty) = fallback.ty else {
                return InferValue::none();
            };
            let Some(out_ty) = self.fresh(0) else {
                return InferValue::none();
            };
            let out = self.graph(
                InferValue {
                    ty: Some(out_ty),
                    never: a.never,
                    ..InferValue::default()
                },
                2,
            );
            if out.ty.is_none() || !self.charge_arena(1, SIZEOF_FAILURE) {
                return InferValue::none();
            }
            self.failures.push(FailureCheck {
                input: a_ty,
                value: out_ty,
                context: None,
                fallback: Some(fb_ty),
                input_note: None,
                graph: out.graph,
                span,
                wrapper: None,
                generic: None,
                op: TokenKind::Eof,
                code: None,
                solved: false,
                never: fallback.never,
            });
            if let Some(gid) = out.graph {
                let g = &mut self.emitted[gid.index()];
                g.operands[0] = a.note;
                g.operands[1] = fallback.note;
                g.operation = TokenKind::Or;
            }
            return out;
        }
        if logical && op == TokenKind::Or && self.named(a_ty, "Option") {
            let Some(payload) = self.argument(a_ty, 0) else {
                return InferValue::none();
            };
            if let Some(exp) = expected
                && !self.unify_as(payload, exp, self.node_expectation)
            {
                return InferValue::none();
            }
            let fallback = self.infer_expression(right, Some(payload));
            if fallback.ty.is_none() {
                return fallback;
            }
            let out = self.graph(
                InferValue {
                    ty: Some(payload),
                    never: a.never,
                    ..InferValue::default()
                },
                2,
            );
            if let Some(gid) = out.graph {
                let g = &mut self.emitted[gid.index()];
                g.operands[0] = a.note;
                g.operands[1] = fallback.note;
                g.operation = TokenKind::Or;
                g.or_kind = CheckedOr::Option;
            }
            return out;
        }
        if op == TokenKind::Or && self.named(a_ty, "Result") {
            let control_exit = matches!(
                self.node(right).kind,
                SyntaxKind::Return | SyntaxKind::Break | SyntaxKind::Continue | SyntaxKind::Stop
            );
            if !control_exit {
                let _ = self.or_result(a_ty);
                return InferValue::none();
            }
            let Some(payload) = self.argument(a_ty, 0) else {
                return InferValue::none();
            };
            if let Some(exp) = expected
                && !self.unify_as(payload, exp, self.node_expectation)
            {
                return InferValue::none();
            }
            let fallback = self.infer_expression(right, Some(payload));
            if fallback.ty.is_none() {
                return fallback;
            }
            let out = self.graph(
                InferValue {
                    ty: Some(payload),
                    never: a.never,
                    ..InferValue::default()
                },
                2,
            );
            if let Some(gid) = out.graph {
                let g = &mut self.emitted[gid.index()];
                g.operands[0] = a.note;
                g.operands[1] = fallback.note;
                g.operation = TokenKind::Or;
                g.or_kind = CheckedOr::Result;
            }
            return out;
        }
        let operand = if logical {
            self.native("Bool", 0)
        } else if op == TokenKind::DotDot {
            self.native("Int", 0)
        } else {
            Some(a_ty)
        };
        let Some(operand_ty) = operand else {
            return InferValue::none();
        };
        if !self.unify_as(
            a_ty,
            operand_ty,
            if logical {
                Some(ErrorCode::ConditionType)
            } else {
                None
            },
        ) {
            return InferValue::none();
        }
        let mut right_type = operand_ty;
        let mut result_ty = if logical || comparison {
            let Some(b) = self.native("Bool", 0) else {
                return InferValue::none();
            };
            b
        } else if op == TokenKind::DotDot {
            let Some(r) = self.native("Range", 0) else {
                return InferValue::none();
            };
            r
        } else {
            operand_ty
        };
        let mut b = InferValue::none();
        if !logical && !comparison && op != TokenKind::DotDot {
            let op_root = self.root(operand_ty);
            let op_kind = self.terms[op_root.index()].shape.kind;
            if !self.checked
                && (self.named(operand_ty, "Time")
                    || self.named(operand_ty, "Duration")
                    || op_kind == SourceTypeKind::Parameter)
            {
                let _ = self.unfinished();
                return InferValue::none();
            }
            if self.named(operand_ty, "Time") && matches!(op, TokenKind::Plus | TokenKind::Minus) {
                let Some(duration) = self.native("Duration", 0) else {
                    return InferValue::none();
                };
                if op == TokenKind::Plus {
                    if let Some(exp) = expected
                        && !self.unify_as(operand_ty, exp, self.node_expectation)
                    {
                        return InferValue::none();
                    }
                    right_type = duration;
                } else {
                    let span = self.span;
                    b = self.infer_expression(right, None);
                    let Some(b_ty) = b.ty else {
                        return InferValue::none();
                    };
                    let br = self.root(b_ty);
                    let (b_var, b_num) = (
                        self.terms[br.index()].variable,
                        self.terms[br.index()].numeric,
                    );
                    if !b_var || b_num != 0 {
                        if self.named(b_ty, "Time") {
                            result_ty = duration;
                        } else {
                            if !self.unify(b_ty, duration, 0) {
                                return InferValue::none();
                            }
                            result_ty = operand_ty;
                        }
                        if let Some(exp) = expected
                            && !self.unify_as(result_ty, exp, self.node_expectation)
                        {
                            return InferValue::none();
                        }
                    } else {
                        let Some(res_f) = self.fresh(0) else {
                            return InferValue::none();
                        };
                        result_ty = res_f;
                        if !self.charge_arena(1, SIZEOF_FAILURE) {
                            return InferValue::none();
                        }
                        if let Some(exp) = expected
                            && !self.unify(result_ty, exp, 0)
                        {
                            return InferValue::none();
                        }
                        let rr = self.root(result_ty);
                        self.terms[rr.index()].deferred = true;
                        self.failures.push(FailureCheck {
                            input: operand_ty,
                            value: result_ty,
                            context: None,
                            fallback: Some(b_ty),
                            input_note: None,
                            graph: None,
                            span,
                            wrapper: None,
                            generic: None,
                            op: TokenKind::Minus,
                            code: self.node_expectation,
                            solved: false,
                            never: false,
                        });
                    }
                }
            } else if self.named(operand_ty, "Duration")
                && matches!(op, TokenKind::Plus | TokenKind::Minus | TokenKind::Star)
            {
                if let Some(exp) = expected
                    && !self.unify_as(operand_ty, exp, self.node_expectation)
                {
                    return InferValue::none();
                }
                if op == TokenKind::Star {
                    let Some(int_ty) = self.native("Int", 0) else {
                        return InferValue::none();
                    };
                    right_type = int_ty;
                }
            } else if self.checked
                && matches!(op, TokenKind::Plus | TokenKind::Minus | TokenKind::Star)
                && self.terms[op_root.index()].variable
                && self.terms[op_root.index()].numeric == 0
                && self.terms[op_root.index()].deferred
            {
                let span = self.span;
                b = self.infer_expression(right, None);
                let Some(b_ty) = b.ty else {
                    return InferValue::none();
                };
                let Some(res_f) = self.fresh(0) else {
                    return InferValue::none();
                };
                result_ty = res_f;
                if !self.charge_arena(1, SIZEOF_FAILURE) {
                    return InferValue::none();
                }
                if let Some(exp) = expected
                    && !self.unify(result_ty, exp, 0)
                {
                    return InferValue::none();
                }
                let rr = self.root(result_ty);
                self.terms[rr.index()].deferred = true;
                self.failures.push(FailureCheck {
                    input: operand_ty,
                    value: result_ty,
                    context: None,
                    fallback: Some(b_ty),
                    input_note: None,
                    graph: None,
                    span,
                    wrapper: None,
                    generic: None,
                    op,
                    code: self.node_expectation,
                    solved: false,
                    never: false,
                });
            } else {
                let numeric = if op_kind == SourceTypeKind::Parameter {
                    Some(operand_ty)
                } else {
                    self.fresh(NUM_ARITH)
                };
                let Some(num_ty) = numeric else {
                    return InferValue::none();
                };
                let code = if self.named(operand_ty, "Byte") {
                    ErrorCode::ByteArithmetic
                } else {
                    ErrorCode::NumberAbility
                };
                if !self.unify_as(operand_ty, num_ty, Some(code)) {
                    return InferValue::none();
                }
                if let Some(exp) = expected
                    && !self.unify_as(operand_ty, exp, self.node_expectation)
                {
                    return InferValue::none();
                }
            }
        }
        if b.ty.is_none() {
            b = if logical {
                self.infer_condition(right, op == TokenKind::And)
            } else {
                self.infer_expression(right, Some(right_type))
            };
        }
        if b.ty.is_none() {
            return InferValue::none();
        }
        let out = self.graph(
            InferValue {
                ty: Some(result_ty),
                never: a.never || (!logical && b.never),
                ..InferValue::default()
            },
            2,
        );
        if let Some(gid) = out.graph {
            let g = &mut self.emitted[gid.index()];
            g.operands[0] = a.note;
            g.operands[1] = b.note;
            g.operation = op;
            g.or_kind = if op == TokenKind::Or {
                CheckedOr::Bool
            } else {
                CheckedOr::Absent
            };
        }
        out
    }

    pub(crate) fn infer_propagate(
        &mut self,
        input: InferValue,
        expected: Option<TermId>,
    ) -> InferValue {
        let Some(in_ty) = input.ty else {
            return input;
        };
        if matches!(
            self.enclosing.owner_kind,
            SyntaxKind::Const | SyntaxKind::ServiceState | SyntaxKind::ServiceEvery
        ) && self.lambda_depth == 0
        {
            let _ = self.problem(
                ErrorCode::TryResult,
                self.span,
                "try has no enclosing function returning Option or Result",
                Some(
                    "try passes a failure upwards from the nearest function or anonymous function \
                     (reference 8.3).",
                ),
                None,
            );
            return InferValue::none();
        }
        let out_ty = match expected {
            Some(e) => e,
            None => {
                let Some(f) = self.fresh(0) else {
                    return InferValue::none();
                };
                f
            }
        };
        let out = self.graph(
            InferValue {
                ty: Some(out_ty),
                never: input.never,
                ..InferValue::default()
            },
            1,
        );
        if out.ty.is_none() || !self.charge_arena(1, SIZEOF_FAILURE) {
            return InferValue::none();
        }
        let fid = FailureId(self.failures.len() as u32);
        self.failures.push(FailureCheck {
            input: in_ty,
            value: out_ty,
            context: Some(self.result),
            fallback: None,
            input_note: input.note,
            graph: out.graph,
            span: self.span,
            wrapper: None,
            generic: None,
            op: TokenKind::Eof,
            code: None,
            solved: false,
            never: input.never,
        });
        if let Some(gid) = out.graph {
            let g = &mut self.emitted[gid.index()];
            g.operands[0] = input.note;
            g.try_result = Some(self.result);
            g.failure = Some(fid);
        }
        let res_root = self.root(self.result);
        if !self.terms[res_root.index()].variable
            && (self.named(in_ty, "Option") || self.named(in_ty, "Result"))
            && !self.solve_failure(fid, false)
        {
            return InferValue::none();
        }
        out
    }
}
