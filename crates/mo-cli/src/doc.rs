use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use mo_base::{DiagBag, SourceMap};
use mo_def::{HOSTOPS, PRIMS};
use mo_service::binary::push_json_string;
use mo_syntax::{SyntaxKind, parse_module};

use crate::cli::format_help;
use crate::identity::MO_EMBEDDED_REFERENCE;

pub(crate) const OPERATIONS: &str = include_str!("../../../docs/agent-operations.md");

type Catalog = BTreeMap<String, BTreeSet<String>>;

fn format_named_signature(signature: &str, param_names: &[&str]) -> String {
    if param_names.is_empty() {
        return signature.to_string();
    }
    let Some(rest) = signature.strip_prefix("fn(") else {
        return signature.to_string();
    };
    let mut depth = 1usize;
    let mut close = None;
    for (idx, ch) in rest.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close_idx) = close else {
        return signature.to_string();
    };
    let params_str = &rest[..close_idx];
    let tail = &rest[close_idx..];
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut pdepth = 0usize;
    for (idx, ch) in params_str.char_indices() {
        match ch {
            '(' | '[' => pdepth += 1,
            ')' | ']' => pdepth = pdepth.saturating_sub(1),
            ',' if pdepth == 0 => {
                parts.push(params_str[start..idx].trim());
                start = idx + 1;
            }
            _ => {}
        }
    }
    let last = params_str[start..].trim();
    if !last.is_empty() {
        parts.push(last);
    }
    if parts.len() != param_names.len() {
        return signature.to_string();
    }
    let named: Vec<String> = param_names
        .iter()
        .zip(parts)
        .map(|(name, ty)| format!("{name}: {ty}"))
        .collect();
    format!("fn({}{tail}", named.join(", "))
}

fn library_catalog() -> Catalog {
    let mut entries = Catalog::new();
    for module in mo_check::default_embedded_library().files {
        let mut sources = SourceMap::new();
        let Ok(file) = sources.add_bytes(module.path, module.bytes) else {
            continue;
        };
        let mut diags = DiagBag::new();
        let Some(parsed) = parse_module(&sources, file, &mut diags) else {
            continue;
        };
        let Some(header) = &parsed.header else {
            continue;
        };
        let tree = &parsed.tree;
        let name = tree
            .node(header.path)
            .children
            .iter()
            .flatten()
            .filter_map(|&part| std::str::from_utf8(tree.node_text(part)?).ok())
            .collect::<Vec<_>>()
            .join(".");
        let Some(expose) = header.expose else {
            continue;
        };
        let exports: BTreeSet<_> = tree
            .node(expose)
            .children
            .iter()
            .flatten()
            .filter_map(|&item| {
                let node = tree.node(item);
                let leaf = if node.kind == SyntaxKind::ExposeAll {
                    node.children.first().copied().flatten()?
                } else {
                    item
                };
                tree.node_text(leaf)
            })
            .collect();
        let Some(items) = tree.node(parsed.root).children.get(1).copied().flatten() else {
            continue;
        };
        for id in tree.node(items).children.iter().flatten() {
            let declaration = tree.node(*id);
            let Some(leaf) = declaration.children.first().copied().flatten() else {
                continue;
            };
            let Some(member) = tree
                .node_text(leaf)
                .filter(|member| exports.contains(member))
            else {
                continue;
            };
            let Ok(member) = std::str::from_utf8(member) else {
                continue;
            };
            let bytes =
                &module.bytes[declaration.span.start as usize..declaration.span.end as usize];
            let Ok(source) = std::str::from_utf8(bytes) else {
                continue;
            };
            let signature = if declaration.kind == SyntaxKind::Fn {
                let body_start = declaration
                    .children
                    .get(5)
                    .copied()
                    .flatten()
                    .map_or(declaration.span.end, |body| tree.node(body).span.start);
                let spec_start = declaration
                    .children
                    .get(4)
                    .copied()
                    .flatten()
                    .filter(|&spec| !tree.node(spec).children.is_empty())
                    .map_or(body_start, |spec| tree.node(spec).span.start);
                let header_len = (spec_start - declaration.span.start) as usize;
                source
                    .get(..header_len)
                    .unwrap_or(source)
                    .lines()
                    .take_while(|line| !line.trim_start().starts_with('#'))
                    .flat_map(str::split_whitespace)
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                source.lines().next().unwrap_or_default().trim().to_string()
            };
            entries
                .entry(format!("{name}.{member}"))
                .or_default()
                .insert(signature);
        }
    }
    for primitive in PRIMS {
        entries
            .entry(format!("{}.{}", primitive.module, primitive.name))
            .or_insert_with(|| {
                BTreeSet::from([format_named_signature(
                    primitive.signature,
                    primitive.param_names,
                )])
            });
    }
    for operation in HOSTOPS {
        let name = if operation.module == "Processes" && operation.name == "stop" {
            "stop_process"
        } else {
            operation.name
        };
        entries
            .entry(format!("{}.{name}", operation.module))
            .or_insert_with(|| {
                BTreeSet::from([format_named_signature(
                    operation.signature,
                    operation.param_names,
                )])
            });
    }
    entries
}

fn reference_excerpt(query: &str) -> Option<String> {
    let (_, rest) = MO_EMBEDDED_REFERENCE.split_once("## 14. The core library\n")?;
    let (library, _) = rest.split_once("## 15.")?;
    let (module, member) = query.rsplit_once('.')?;
    let mut relevant = false;
    for paragraph in library.split("\n\n") {
        let paragraph = paragraph.trim();
        if let Some(heading) = paragraph
            .strip_prefix("**")
            .and_then(|p| p.split_once("**"))
            .map(|(heading, _)| heading)
        {
            let name = heading
                .strip_prefix('[')
                .and_then(|h| h.split_once(']').map(|(name, _)| name))
                .unwrap_or(heading);
            relevant = name.split('(').next() == Some(module);
        }
        let mut from = 0;
        for (offset, code) in paragraph.split(char::from(96)).enumerate() {
            if offset % 2 == 1 {
                let name = code
                    .split(['(', '[', ':', ' ', '\n'])
                    .next()
                    .unwrap_or_default();
                if name == query || (relevant && name == member) {
                    let sentence_end = paragraph[from..]
                        .find(". ")
                        .map_or(paragraph.len(), |end| from + end + 1);
                    let excerpt = paragraph[from.saturating_sub(1)..sentence_end]
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    if excerpt.len() <= 380 {
                        return Some(excerpt);
                    }
                }
            }
            from += code.len() + 1;
        }
    }
    None
}

pub(crate) fn lookup(query: Option<&str>, list: bool, json: bool) -> Option<String> {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    let catalog = CATALOG.get_or_init(library_catalog);
    let query = query.unwrap_or("");
    let mut lines = Vec::new();
    if query == "operations" && !list {
        lines.push("Run mo guide operations for the embedded operations guide.".to_string());
    } else if query == "cli" && !list {
        let help = format_help(None);
        let (_, commands) = help.split_once("Commands:\n")?;
        let names = commands
            .lines()
            .take_while(|line| !line.is_empty())
            .filter_map(|line| line.split_whitespace().next())
            .collect::<Vec<_>>();
        lines.push(format!(
            "Commands: {}. Run mo <command> --help for flags.",
            names.join(", ")
        ));
    } else if !list && let Some(signatures) = catalog.get(query) {
        lines.push(query.to_string());
        lines.extend(signatures.iter().take(2).cloned());
        if let Some(prose) = reference_excerpt(query)
            .filter(|p| p.len() + lines.iter().map(String::len).sum::<usize>() <= 560)
        {
            lines.push(prose);
        }
    } else {
        let names = if query.is_empty() && !list {
            catalog
                .keys()
                .filter_map(|key| key.rsplit_once('.').map(|(module, _)| module))
                .chain(["cli", "operations"])
                .collect::<BTreeSet<_>>()
        } else if query.is_empty() {
            catalog
                .keys()
                .map(String::as_str)
                .chain(["cli", "operations"])
                .collect()
        } else {
            catalog
                .keys()
                .filter(|key| {
                    key.as_str() == query
                        || key
                            .strip_prefix(query)
                            .is_some_and(|tail| tail.starts_with('.'))
                })
                .map(String::as_str)
                .collect()
        };
        if names.is_empty() {
            return None;
        }
        lines.extend(names.into_iter().map(str::to_string));
    }
    if json {
        let mut out = String::from(r#"{"query":"#);
        push_json_string(&mut out, query);
        out.push_str(r#","entries":["#);
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_string(&mut out, line);
        }
        out.push_str("]}\n");
        Some(out)
    } else {
        lines.push(String::new());
        Some(lines.join("\n"))
    }
}
