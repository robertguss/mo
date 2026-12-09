use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use mo_base::{LineCol, SourceMap, Span};
use mo_check::{CheckedProgram, ModuleId};
use mo_def::limits::{MO_LIMIT_GIT_OUTPUT, MO_LIMIT_MUTANTS};
use mo_syntax::{NodeId, SyntaxKind, SyntaxTree, TokenKind};

struct Swap {
    from: TokenKind,
    to: Option<&'static str>,
}

struct Row {
    kind: &'static str,
    swaps: &'static [Swap],
}

const ROWS: &[Row] = &[
    Row {
        kind: "boundary",
        swaps: &[
            Swap {
                from: TokenKind::Lt,
                to: Some("<="),
            },
            Swap {
                from: TokenKind::Le,
                to: Some("<"),
            },
            Swap {
                from: TokenKind::Gt,
                to: Some(">="),
            },
            Swap {
                from: TokenKind::Ge,
                to: Some(">"),
            },
        ],
    },
    Row {
        kind: "negate",
        swaps: &[
            Swap {
                from: TokenKind::Eq,
                to: Some("!="),
            },
            Swap {
                from: TokenKind::Ne,
                to: Some("=="),
            },
            Swap {
                from: TokenKind::Lt,
                to: Some(">="),
            },
            Swap {
                from: TokenKind::Le,
                to: Some(">"),
            },
            Swap {
                from: TokenKind::Gt,
                to: Some("<="),
            },
            Swap {
                from: TokenKind::Ge,
                to: Some("<"),
            },
        ],
    },
    Row {
        kind: "logic",
        swaps: &[
            Swap {
                from: TokenKind::And,
                to: Some("or"),
            },
            Swap {
                from: TokenKind::Or,
                to: Some("and"),
            },
        ],
    },
    Row {
        kind: "not",
        swaps: &[Swap {
            from: TokenKind::Not,
            to: Some(""),
        }],
    },
    Row {
        kind: "arithmetic",
        swaps: &[
            Swap {
                from: TokenKind::Plus,
                to: Some("-"),
            },
            Swap {
                from: TokenKind::Minus,
                to: Some("+"),
            },
            Swap {
                from: TokenKind::Star,
                to: Some("/"),
            },
            Swap {
                from: TokenKind::Slash,
                to: Some("*"),
            },
        ],
    },
    Row {
        kind: "bool",
        swaps: &[
            Swap {
                from: TokenKind::True,
                to: Some("false"),
            },
            Swap {
                from: TokenKind::False,
                to: Some("true"),
            },
        ],
    },
    Row {
        kind: "int",
        swaps: &[Swap {
            from: TokenKind::Int,
            to: None,
        }],
    },
];

fn operator_spelling(token: TokenKind) -> Option<&'static str> {
    match token {
        TokenKind::Eq => Some("=="),
        TokenKind::Ne => Some("!="),
        TokenKind::Lt => Some("<"),
        TokenKind::Le => Some("<="),
        TokenKind::Gt => Some(">"),
        TokenKind::Ge => Some(">="),
        TokenKind::And => Some("and"),
        TokenKind::Or => Some("or"),
        TokenKind::Plus => Some("+"),
        TokenKind::Minus => Some("-"),
        TokenKind::Star => Some("*"),
        TokenKind::Slash => Some("/"),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct Mutant {
    pub function: usize,
    pub module: usize,
    pub span: Span,
    pub position: LineCol,
    pub kind: &'static str,
    pub original: String,
    pub replacement: String,
}

fn value_of(c: u8) -> u8 {
    if c <= b'9' {
        c - b'0'
    } else if c >= b'a' {
        c - b'a' + 10
    } else {
        c - b'A' + 10
    }
}

fn raise_int_literal(text: &[u8]) -> String {
    let prefix = if text.len() > 2 && text[0] == b'0' && (text[1] == b'x' || text[1] == b'b') {
        2usize
    } else {
        0usize
    };
    let base: u8 = if prefix == 0 {
        10
    } else if text[1] == b'x' {
        16
    } else {
        2
    };
    let lower = text[prefix..].iter().any(|&b| b.is_ascii_lowercase());
    let mut out = vec![0u8; text.len() + 1];
    out[1..].copy_from_slice(text);
    let mut carry = true;
    let mut i = text.len();
    while carry && i > prefix {
        if out[i] == b'_' {
            i -= 1;
            continue;
        }
        let mut value = value_of(out[i]) + 1;
        carry = value == base;
        if carry {
            value = 0;
        }
        out[i] = if value < 10 {
            b'0' + value
        } else {
            (if lower { b'a' } else { b'A' }) + value - 10
        };
        i -= 1;
    }
    let slice = if !carry {
        &out[1..]
    } else {
        for k in 0..prefix {
            out[k] = out[k + 1];
        }
        out[prefix] = b'1';
        &out[..]
    };
    String::from_utf8_lossy(slice).into_owned()
}

struct Walker<'a> {
    sources: &'a SourceMap,
    tree: &'a SyntaxTree,
    bytes: &'a [u8],
    function: usize,
    module: usize,
    items: Vec<Mutant>,
    limit_exceeded: bool,
}

impl Walker<'_> {
    fn site(&mut self, token: TokenKind, span: Span) {
        let orig_bytes = &self.bytes[span.start as usize..span.end as usize];
        let original = String::from_utf8_lossy(orig_bytes).into_owned();
        let position = self
            .sources
            .position(span.file, span.start)
            .unwrap_or(LineCol { line: 1, column: 1 });
        for row in ROWS {
            for swap in row.swaps {
                if swap.from != token {
                    continue;
                }
                if (self.items.len() as u64) >= MO_LIMIT_MUTANTS {
                    self.limit_exceeded = true;
                    return;
                }
                let replacement = match swap.to {
                    Some(s) => s.to_string(),
                    None => raise_int_literal(orig_bytes),
                };
                self.items.push(Mutant {
                    function: self.function,
                    module: self.module,
                    span,
                    position,
                    kind: row.kind,
                    original: original.clone(),
                    replacement,
                });
            }
        }
    }

    fn operator_span(&self, node_id: NodeId) -> Span {
        let node = self.tree.node(node_id);
        let left_end =
            node.children[0].map_or(node.span.start, |id| self.tree.node(id).span.end) as usize;
        let right_start =
            node.children[1].map_or(node.span.end, |id| self.tree.node(id).span.start) as usize;
        let mut at = left_end;
        while at < right_start && matches!(self.bytes[at], b' ' | b'\t' | b'\n' | b'\r' | b'#') {
            if self.bytes[at] == b'#' {
                at += 1;
                while at < right_start && self.bytes[at] != b'\n' && self.bytes[at] != b'\r' {
                    at += 1;
                }
            } else {
                at += 1;
            }
        }
        #[expect(
            clippy::expect_used,
            reason = "operator_span is only called after operator_spelling succeeds"
        )]
        let spelling = operator_spelling(node.token).expect("listed binary operator");
        debug_assert!(
            at + spelling.len() <= right_start
                && &self.bytes[at..at + spelling.len()] == spelling.as_bytes()
        );
        Span::new(node.span.file, at as u32, (at + spelling.len()) as u32)
    }

    fn walk(&mut self, node_opt: Option<NodeId>) {
        if self.limit_exceeded {
            return;
        }
        let Some(node_id) = node_opt else {
            return;
        };
        let node = self.tree.node(node_id);
        let kind = node.kind;
        let token = node.token;
        let span = node.span;
        if matches!(kind, SyntaxKind::True | SyntaxKind::False | SyntaxKind::Int) {
            self.site(token, span);
            return;
        }
        let children: Vec<Option<NodeId>> = node.children.clone();
        if kind == SyntaxKind::Binary {
            self.walk(children[0]);
            let rhs_is_jump = token == TokenKind::Or
                && children[1].is_some_and(|rhs| {
                    matches!(
                        self.tree.node(rhs).kind,
                        SyntaxKind::Return | SyntaxKind::Break | SyntaxKind::Continue
                    )
                });
            if !rhs_is_jump && operator_spelling(token).is_some() {
                let op_span = self.operator_span(node_id);
                self.site(token, op_span);
            }
            self.walk(children[1]);
            return;
        }
        if kind == SyntaxKind::BinaryChain {
            for (i, &child) in children.iter().enumerate() {
                if i % 2 == 0 {
                    self.walk(child);
                } else if let Some(cid) = child {
                    let cnode = self.tree.node(cid);
                    self.site(cnode.token, cnode.span);
                }
            }
            return;
        }
        let from = usize::from(kind == SyntaxKind::Arm);
        let to = if matches!(kind, SyntaxKind::Is | SyntaxKind::Position) {
            children.len().saturating_sub(1)
        } else {
            children.len()
        };
        if kind == SyntaxKind::Not {
            debug_assert_eq!(
                &self.bytes[span.start as usize..span.start as usize + 3],
                b"not"
            );
            self.site(
                TokenKind::Not,
                Span::new(span.file, span.start, span.start + 3),
            );
        }
        for &child in &children[from..to] {
            self.walk(child);
        }
    }
}

#[must_use]
pub fn module_tested(program: &CheckedProgram, module: ModuleId) -> bool {
    let idx = module.index();
    let m = &program.modules.modules[idx];
    if m.is_black_box_test {
        return false;
    }
    idx == 0 || (!m.library && !m.is_dependency())
}

fn run_git_readonly(args: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.pager=cat",
        "-c",
        "core.quotepath=false",
        "-c",
        "diff.external=",
        "-c",
        "credential.helper=",
        "-c",
        "submodule.recurse=false",
        "-c",
        "protocol.ext.allow=never",
    ])
    .args(args);
    for var in [
        "GIT_CONFIG",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_TEMPLATE_DIR",
        "GIT_EXTERNAL_DIFF",
        "GIT_ASKPASS",
        "SSH_ASKPASS",
        "GIT_SSH",
        "GIT_SSH_COMMAND",
    ] {
        cmd.env_remove(var);
    }
    let mut child = cmd
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run git: {e}"))?;
    let Some(mut stdout) = child.stdout.take() else {
        return Err("git stdout unavailable".to_string());
    };
    let stderr_pipe = child.stderr.take();
    let (bytes_res, err_bytes) = std::thread::scope(|s| {
        let err_handle = s.spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut se) = stderr_pipe {
                let _ = se.by_ref().take(65_536).read_to_end(&mut buf);
            }
            buf
        });
        let mut bytes = Vec::new();
        let read_res = stdout
            .by_ref()
            .take(MO_LIMIT_GIT_OUTPUT + 1)
            .read_to_end(&mut bytes);
        let err_buf = err_handle.join().unwrap_or_default();
        (read_res.map(|_| bytes), err_buf)
    });
    let bytes = bytes_res.map_err(|e| format!("could not read git output: {e}"))?;
    if bytes.len() as u64 > MO_LIMIT_GIT_OUTPUT {
        let _ = child.kill();
        let _ = child.wait();
        return Err("git diff output exceeded MO_LIMIT_GIT_OUTPUT".to_string());
    }
    let status = child.wait().map_err(|e| format!("git wait failed: {e}"))?;
    if !status.success() {
        let err = String::from_utf8_lossy(&err_bytes).trim().to_string();
        return Err(if err.is_empty() {
            "git command failed".to_string()
        } else {
            err
        });
    }
    Ok(bytes)
}

fn unquote_git_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim_end_matches('\r');
    let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return Some(trimmed.to_string());
    };
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'0'..=b'3' if i + 3 < bytes.len() => {
                    let o0 = bytes[i + 1].wrapping_sub(b'0');
                    let o1 = bytes[i + 2].wrapping_sub(b'0');
                    let o2 = bytes[i + 3].wrapping_sub(b'0');
                    if o1 < 8 && o2 < 8 {
                        out.push((o0 << 6) | (o1 << 3) | o2);
                        i += 4;
                    } else {
                        out.push(bytes[i + 1]);
                        i += 2;
                    }
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn parse_diff_plus_path(line: &str) -> Option<Option<String>> {
    let rest = line.strip_prefix("+++ ")?;
    if rest == "/dev/null" || rest.starts_with("/dev/null\t") {
        return Some(None);
    }
    let unquoted = unquote_git_path(rest)?;
    let rel = unquoted.strip_prefix("b/")?;
    Some(Some(rel.to_string()))
}

fn parse_hunk_new_range(header: &str) -> Option<(u32, u32)> {
    let plus_pos = header.find('+')?;
    let rest = &header[plus_pos + 1..];
    let token = rest.split_whitespace().next()?;
    let (start_s, count_s) = match token.split_once(',') {
        Some((s, c)) => (s, Some(c)),
        None => (token, None),
    };
    let start: u32 = start_s.parse().ok()?;
    let count: u32 = match count_s {
        Some(c) => c.parse().ok()?,
        None => 1,
    };
    if count == 0 {
        Some((start.max(1), start.max(1)))
    } else {
        Some((start, start.saturating_add(count.saturating_sub(1))))
    }
}

pub fn collect_changed_lines(
    entry_path: &Path,
    base_ref: Option<&str>,
) -> Result<HashMap<PathBuf, Vec<(u32, u32)>>, String> {
    let resolved = fs::canonicalize(entry_path)
        .map_err(|e| format!("could not resolve {}: {e}", entry_path.display()))?;
    let dir = resolved
        .parent()
        .ok_or_else(|| "entry path has no parent directory".to_string())?;
    let dir_str = dir
        .to_str()
        .ok_or_else(|| "entry directory is not valid UTF-8".to_string())?;
    let top_bytes = run_git_readonly(&["-C", dir_str, "rev-parse", "--show-toplevel"])?;
    let top_str = std::str::from_utf8(&top_bytes)
        .map_err(|_| "git repository path is not valid UTF-8".to_string())?
        .trim_end_matches(['\r', '\n']);
    let top_path = fs::canonicalize(top_str)
        .map_err(|e| format!("could not resolve git root {top_str}: {e}"))?;

    let target_ref = base_ref.unwrap_or("HEAD");
    if target_ref.is_empty()
        || target_ref.starts_with('-')
        || target_ref.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(format!("invalid git base ref `{target_ref}`"));
    }
    let diff_bytes = run_git_readonly(&[
        "-C",
        top_str,
        "diff",
        "--unified=0",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        target_ref,
        "--",
    ])?;
    let diff_text = String::from_utf8_lossy(&diff_bytes);
    let mut map: HashMap<PathBuf, Vec<(u32, u32)>> = HashMap::new();
    let mut cur_file: Option<PathBuf> = None;
    let mut in_header = false;
    for line in diff_text.lines() {
        if line.starts_with("diff --git ") {
            cur_file = None;
            in_header = true;
        } else if in_header && let Some(parsed) = parse_diff_plus_path(line) {
            cur_file = parsed.map(|rel| {
                let full = top_path.join(rel);
                fs::canonicalize(&full).unwrap_or(full)
            });
        } else if line.starts_with("@@ ") {
            in_header = false;
            if let Some(ref file) = cur_file
                && let Some(range) = parse_hunk_new_range(line)
            {
                map.entry(file.clone()).or_default().push(range);
            }
        }
    }

    if let Ok(untracked) = run_git_readonly(&[
        "-C",
        top_str,
        "ls-files",
        "--others",
        "--exclude-standard",
        "-z",
    ]) {
        for raw in untracked.split(|&b| b == 0) {
            if raw.is_empty() {
                continue;
            }
            if let Ok(rel) = std::str::from_utf8(raw)
                && rel.ends_with(".mo")
            {
                let full = top_path.join(rel);
                let canon = fs::canonicalize(&full).unwrap_or(full);
                map.entry(canon).or_default().push((1, u32::MAX));
            }
        }
    }

    Ok(map)
}

pub fn list_mutants(
    program: &CheckedProgram,
    sources: &SourceMap,
) -> Result<Vec<Mutant>, &'static str> {
    list_mutants_filtered(program, sources, None)
}

pub fn list_mutants_filtered(
    program: &CheckedProgram,
    sources: &SourceMap,
    changed_lines: Option<&HashMap<PathBuf, Vec<(u32, u32)>>>,
) -> Result<Vec<Mutant>, &'static str> {
    let mut places: Vec<(usize, usize, u32)> = Vec::new();
    for (i, func) in program.functions.iter().enumerate() {
        let sym = program.interfaces.symbol(func.symbol);
        if !module_tested(program, sym.module) {
            continue;
        }
        let tree = &program.modules.module(sym.module).syntax.tree;
        let decl = tree.node(sym.declaration);
        if decl.kind != SyntaxKind::Fn {
            continue;
        }
        if let Some(changed) = changed_lines {
            let Some(src) = sources.get(decl.span.file) else {
                continue;
            };
            let raw_path = PathBuf::from(src.path_lossy().into_owned());
            let canon = fs::canonicalize(&raw_path).unwrap_or(raw_path);
            let Some(ranges) = changed.get(&canon) else {
                continue;
            };
            let fn_start = sources
                .position(decl.span.file, decl.span.start)
                .map_or(0, |p| p.line);
            let fn_end = sources
                .position(decl.span.file, decl.span.end.saturating_sub(1))
                .map_or(fn_start, |p| p.line);
            let touches = ranges
                .iter()
                .any(|&(r_start, r_end)| fn_start <= r_end && r_start <= fn_end);
            if !touches {
                continue;
            }
        }
        places.push((i, sym.module.index(), decl.span.start));
    }
    places.sort_by_key(|&(_, m, start)| (m, start));

    let mut all = Vec::new();
    for (func_idx, mod_idx, _) in places {
        let sym = program
            .interfaces
            .symbol(program.functions[func_idx].symbol);
        let loaded = &program.modules.modules[mod_idx];
        let tree = &loaded.syntax.tree;
        let decl = tree.node(sym.declaration);
        let Some(src) = sources.get(decl.span.file) else {
            continue;
        };
        let body = decl.children.get(5).copied().flatten();
        let mut walker = Walker {
            sources,
            tree,
            bytes: src.bytes(),
            function: func_idx,
            module: mod_idx,
            items: std::mem::take(&mut all),
            limit_exceeded: false,
        };
        walker.walk(body);
        if walker.limit_exceeded {
            return Err("the program has more mutants than mo test makes");
        }
        all = walker.items;
    }
    Ok(all)
}

pub fn mutant_sources(
    program: &CheckedProgram,
    sources: &SourceMap,
    mutant: &Mutant,
) -> Option<SourceMap> {
    let changed = sources.get(mutant.span.file)?;
    let orig = changed.bytes();
    let mut mutated = Vec::with_capacity(
        orig.len() - (mutant.span.end - mutant.span.start) as usize + mutant.replacement.len(),
    );
    mutated.extend_from_slice(&orig[..mutant.span.start as usize]);
    mutated.extend_from_slice(mutant.replacement.as_bytes());
    mutated.extend_from_slice(&orig[mutant.span.end as usize..]);

    let mut out = SourceMap::new();
    for (k, module) in program.modules.modules.iter().enumerate() {
        let file_id = module.syntax.tree.node(module.syntax.root).span.file;
        let f = sources.get(file_id)?;
        let bytes = if k == mutant.module {
            mutated.clone()
        } else {
            f.bytes().to_vec()
        };
        out.add_bytes(f.path_bytes().to_vec(), bytes).ok()?;
    }
    Some(out)
}
