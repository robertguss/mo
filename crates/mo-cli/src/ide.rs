use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use mo_base::Span;
use mo_check::{CheckedProgram, ModuleId, SymRef};
use mo_service::binary::push_json_string;
use mo_syntax::{NodeId, SyntaxKind};

use crate::analysis::{Analysis, Hit, hit_at, references, type_text};

fn module_at(program: &CheckedProgram, file: u32) -> Option<ModuleId> {
    program
        .modules
        .modules
        .iter()
        .find(|m| m.file == file)
        .map(|m| m.id)
}

fn name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'?')
}

fn name_start(bytes: &[u8], end: usize) -> usize {
    bytes[..end]
        .iter()
        .rposition(|&b| !name_byte(b))
        .map_or(0, |i| i + 1)
}

fn qualifier(program: &CheckedProgram, module: ModuleId, name: &str) -> Option<ModuleId> {
    let scope = program.interfaces.scope(module);
    scope
        .aliases
        .iter()
        .find(|a| a.name == name)
        .map(|a| a.module)
        .or_else(|| {
            program
                .modules
                .modules
                .iter()
                .find(|m| m.library && m.local_name == name)
                .map(|m| m.id)
        })
}

fn completion_kind(kind: SyntaxKind) -> u32 {
    match kind {
        SyntaxKind::Fn => 3,
        SyntaxKind::Struct => 22,
        SyntaxKind::Enum => 13,
        SyntaxKind::CaseDecl => 20,
        SyntaxKind::Const => 21,
        SyntaxKind::Ability => 8,
        _ => 6,
    }
}

pub(crate) fn completion(analysis: &Analysis, file: u32, offset: u32) -> String {
    let mut choices = BTreeMap::new();
    if let Some(program) = &analysis.program
        && let Some(source) = analysis.sources.get(file)
        && let Some(module) = module_at(program, file)
    {
        let bytes = source.bytes();
        let end = (offset as usize).min(bytes.len());
        let start = name_start(bytes, end);
        let prefix = &bytes[start..end];
        let scope = program.interfaces.scope(module);
        if let Some(dot) = start.checked_sub(1).filter(|&at| bytes[at] == b'.') {
            let receiver_start = name_start(bytes, dot);
            let spelling = std::str::from_utf8(&bytes[receiver_start..dot]).unwrap_or_default();
            if let Some(owner) = qualifier(program, module, spelling) {
                for sym in &program.interfaces.scope(owner).symbols {
                    if sym.exported {
                        choices.insert(sym.name.as_str(), completion_kind(sym.decl_kind));
                    }
                }
            }
            if let Some(symbol) = scope.find_symbol_index(spelling.as_bytes()) {
                let sym = program.interfaces.symbol(SymRef::new(module, symbol));
                for &case in &sym.cases {
                    choices.insert(
                        program
                            .interfaces
                            .symbol(SymRef::new(module, case))
                            .name
                            .as_str(),
                        22,
                    );
                }
            }
            let receiver = hit_at(analysis, file, dot as u32)
                .filter(|hit| hit.type_id.is_some())
                .or_else(|| {
                    dot.checked_sub(1)
                        .and_then(|at| hit_at(analysis, file, at as u32))
                });
            if let Some(ty) = receiver.and_then(|hit| hit.type_id) {
                let ty = program.signatures.types.get(ty);
                if let Some(owner) = ty.owner.as_source()
                    && let Some((_, signature)) = program.signatures.data_signature_by_symbol(owner)
                    && (owner.module == module || program.interfaces.symbol(owner).insides)
                {
                    for field in &signature.fields {
                        if let Some(name) = field.name.as_deref() {
                            choices.insert(name, 5);
                        }
                    }
                }
                let accepts = |function: mo_check::TypeId| {
                    let function = program.signatures.types.get(function);
                    function
                        .arguments
                        .first()
                        .filter(|_| function.arguments.len() > 1)
                        .is_some_and(|&first| {
                            let first = program.signatures.types.get(first);
                            first.owner == ty.owner && first.name == ty.name
                        })
                };
                for sig in &program.signatures.native {
                    if accepts(sig.ty) && !sig.spec_only {
                        choices.insert(sig.name.as_str(), 2);
                    }
                }
                for sig in &program.signatures.functions {
                    let sym = program.interfaces.symbol(sig.function);
                    if (sym.module == module || sym.exported) && sig.ty.is_some_and(accepts) {
                        choices.insert(sym.name.as_str(), 2);
                    }
                }
            }
        } else {
            for symbol in &scope.symbols {
                if symbol.owner.is_none() {
                    choices.insert(symbol.name.as_str(), completion_kind(symbol.decl_kind));
                }
            }
            for imported in &scope.imported {
                choices.insert(
                    imported.name.as_str(),
                    completion_kind(program.interfaces.symbol(imported.symbol).decl_kind),
                );
            }
            for alias in &scope.aliases {
                choices.insert(alias.name.as_str(), 9);
            }
        }
        choices.retain(|name, _| name.as_bytes().starts_with(prefix));
    }
    let mut out = String::from("[");
    for (i, (label, kind)) in choices.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"label\":");
        push_json_string(&mut out, label);
        let _ = write!(out, ",\"kind\":{kind}}}");
    }
    out.push(']');
    out
}

pub(crate) fn signature_help(analysis: &Analysis, file: u32, offset: u32) -> Option<String> {
    let program = analysis.program.as_ref()?;
    let source = analysis.sources.get(file)?;
    let module = module_at(program, file)?;
    let tree = &program.modules.module(module).syntax.tree;
    let bytes = source.bytes();
    let caret = (offset as usize).min(bytes.len());
    let content_end = bytes[..caret].trim_ascii_end().len();
    let (opening, args) = (0..tree.node_count())
        .filter_map(|id| {
            let node = tree.node(NodeId(id as u32));
            if node.kind != SyntaxKind::Call || node.span.end < content_end as u32 {
                return None;
            }
            let args = *node.children.last()?;
            let args_node = tree.node(args?);
            let start = node.span.start as usize;
            let stop = (args_node.span.start as usize).min(caret);
            let opening = start + bytes.get(start..stop)?.iter().rposition(|&b| b == b'(')?;
            (opening < caret).then_some((opening, args_node))
        })
        .max_by_key(|(opening, _)| *opening)?;
    let name_end = bytes[..opening].trim_ascii_end().len();
    let start = name_start(bytes, name_end);
    let spelling = std::str::from_utf8(bytes.get(start..name_end)?).ok()?;
    let found = name_end
        .checked_sub(1)
        .and_then(|at| hit_at(analysis, file, at as u32))
        .and_then(|hit| hit.symbol());
    let scope = program.interfaces.scope(module);
    let symbol = found.or_else(|| {
        if let Some(dot) = start.checked_sub(1).filter(|&at| bytes[at] == b'.') {
            let base = std::str::from_utf8(&bytes[name_start(bytes, dot)..dot]).ok()?;
            let owner = qualifier(program, module, base)?;
            let idx = program
                .interfaces
                .scope(owner)
                .find_symbol_index(spelling.as_bytes())?;
            Some(SymRef::new(owner, idx))
        } else {
            scope
                .find_symbol_index(spelling.as_bytes())
                .map(|idx| SymRef::new(module, idx))
                .or_else(|| {
                    scope
                        .imported
                        .iter()
                        .find(|a| a.name == spelling)
                        .map(|a| a.symbol)
                })
        }
    });
    let (ty, params) = if let Some(sym) = symbol {
        let (_, signature) = program.signatures.function_signature_by_symbol(sym)?;
        let definition = program.interfaces.symbol(sym);
        let tree = &program.modules.module(sym.module).syntax.tree;
        let declaration = tree.node(definition.declaration);
        let params = declaration
            .children
            .get(1)
            .copied()
            .flatten()
            .map(|id| {
                tree.node(id)
                    .children
                    .iter()
                    .flatten()
                    .filter_map(|&param| {
                        let name = tree.node(param).children.first().copied().flatten()?;
                        std::str::from_utf8(tree.node_text(name)?).ok()
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        (signature.ty?, params)
    } else {
        let module_name = start
            .checked_sub(1)
            .filter(|&at| bytes[at] == b'.')
            .and_then(|dot| std::str::from_utf8(&bytes[name_start(bytes, dot)..dot]).ok());
        let signature = program
            .signatures
            .native
            .iter()
            .find(|sig| sig.name == spelling && module_name == Some(sig.module.as_str()))?;
        let native_params: Vec<&str> = mo_def::PRIMS
            .iter()
            .find(|p| p.module == signature.module && p.name == signature.name)
            .map(|p| p.param_names.to_vec())
            .or_else(|| {
                let host_name =
                    if signature.module == "Processes" && signature.name == "stop_process" {
                        "stop"
                    } else {
                        signature.name.as_str()
                    };
                mo_def::HOSTOPS
                    .iter()
                    .find(|h| h.module == signature.module && h.name == host_name)
                    .map(|h| h.param_names.to_vec())
            })
            .unwrap_or_default();
        (signature.ty, native_params)
    };
    let function = program.signatures.types.get(ty);
    let (result, arguments) = function.arguments.split_last()?;
    let labels: Vec<_> = arguments
        .iter()
        .enumerate()
        .map(|(i, &ty)| {
            let text = type_text(program, ty);
            params
                .get(i)
                .map_or_else(|| text.clone(), |name| format!("{name}: {text}"))
        })
        .collect();
    let active = args
        .children
        .iter()
        .flatten()
        .filter(|&&arg| {
            let end = tree.node(arg).span.end as usize;
            bytes
                .get(end..caret)
                .is_some_and(|tail| tail.trim_ascii_start().starts_with(b","))
        })
        .count()
        .min(labels.len().saturating_sub(1));
    let mut out = String::from("{\"signatures\":[{\"label\":");
    push_json_string(
        &mut out,
        &format!(
            "{spelling}({}) : {}",
            labels.join(", "),
            type_text(program, *result)
        ),
    );
    out.push_str(",\"parameters\":[");
    for (i, label) in labels.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"label\":");
        push_json_string(&mut out, label);
        out.push('}');
    }
    let _ = write!(
        out,
        "]}}],\"activeSignature\":0,\"activeParameter\":{active}}}"
    );
    Some(out)
}

pub(crate) fn symbol_kind(kind: SyntaxKind) -> u32 {
    match kind {
        SyntaxKind::Fn => 12,
        SyntaxKind::Struct => 23,
        SyntaxKind::Enum => 10,
        SyntaxKind::CaseDecl => 22,
        SyntaxKind::Const => 14,
        SyntaxKind::Ability => 11,
        _ => 5,
    }
}

fn suffix_name(analysis: &Analysis, span: Span, name: &[u8]) -> Option<Span> {
    let text = analysis
        .sources
        .get(span.file)?
        .bytes()
        .get(span.start as usize..span.end as usize)?;
    let prefix = text.strip_suffix(name)?;
    if prefix.is_empty() || prefix.ends_with(b".") {
        Some(Span::new(
            span.file,
            span.end.checked_sub(name.len() as u32)?,
            span.end,
        ))
    } else {
        None
    }
}

pub(crate) fn rename_spans(analysis: &Analysis, hit: &Hit, replacement: &str) -> Option<Vec<Span>> {
    let program = analysis.program.as_ref()?;
    let definition = hit.definition?;
    let old = analysis
        .sources
        .get(definition.file)?
        .bytes()
        .get(definition.start as usize..definition.end as usize)?;
    let mut sources = mo_base::SourceMap::new();
    let file = sources
        .add_bytes("rename.mo", replacement.as_bytes())
        .ok()?;
    let mut diagnostics = mo_base::DiagBag::new();
    let parsed = mo_syntax::parse_fragment(&sources, file, &mut diagnostics)?;
    let tree = &parsed.tree;
    let items = tree.node(parsed.root).children.get(1).copied().flatten()?;
    let [Some(statement)] = tree.node(items).children.as_slice() else {
        return None;
    };
    let statement = tree.node(*statement);
    let [Some(name)] = statement.children.as_slice() else {
        return None;
    };
    let token = tree.node(*name);
    let expected = if old.first()?.is_ascii_uppercase() {
        SyntaxKind::CapName
    } else {
        SyntaxKind::Name
    };
    if diagnostics.has_any()
        || statement.kind != SyntaxKind::ExprStmt
        || token.kind != expected
        || token.span.start != 0
        || token.span.end as usize != replacement.len()
        || old.ends_with(b"?") != replacement.ends_with('?')
    {
        return None;
    }
    let module = program
        .modules
        .modules
        .iter()
        .find(|m| m.file == definition.file)?;
    if module.library || module.is_dependency() {
        return None;
    }
    let mut spans: BTreeSet<_> = references(analysis, hit)
        .into_iter()
        .filter_map(|span| suffix_name(analysis, span, old))
        .map(|span| (span.file, span.start, span.end))
        .collect();
    if let Some(symbol) = hit.symbol() {
        let sym = program.interfaces.symbol(symbol);
        if sym.overload_count > 1
            || sym.owner.is_some()
            || mo_check::is_source_builtin(replacement.as_bytes())
        {
            return None;
        }
        for m in &program.modules.modules {
            let scope = program.interfaces.scope(m.id);
            if (m.id == symbol.module || spans.iter().any(|&(file, _, _)| file == m.file))
                && replacement.as_bytes() != old
                && (scope.find_symbol_index(replacement.as_bytes()).is_some()
                    || scope.imported.iter().any(|name| name.name == replacement))
            {
                return None;
            }
            for imported in scope.imported.iter().filter(|item| item.symbol == symbol) {
                if let Some(name) = suffix_name(analysis, imported.origin_span, old) {
                    spans.insert((name.file, name.start, name.end));
                }
            }
        }
        let tree = &module.syntax.tree;
        if let Some(expose) = module.syntax.header.as_ref().and_then(|h| h.expose) {
            for id in tree.node(expose).children.iter().flatten() {
                let node = tree.node(*id);
                let leaf = if node.kind == SyntaxKind::ExposeAll {
                    node.children.first().copied().flatten().unwrap_or(*id)
                } else {
                    *id
                };
                if tree.node_text(leaf) == Some(old) {
                    let span = tree.node(leaf).span;
                    spans.insert((span.file, span.start, span.end));
                }
            }
        }
    } else if replacement.as_bytes() != old && hit.has_binding_named(program, replacement) {
        return None;
    }
    Some(
        spans
            .into_iter()
            .map(|(file, start, end)| Span::new(file, start, end))
            .collect(),
    )
}
