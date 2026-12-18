use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};

use mo_base::{DiagBag, Span};
use mo_def::limits::{MO_LIMIT_LSP_EXAMPLE_SECONDS, MO_LIMIT_LSP_MESSAGE_SIZE};
use mo_service::binary::push_json_string;
use mo_service::{JsonValue, parse_json};
use mo_test::{ObservationKind, TestConfig, TestTotals};

use crate::analysis::{Analysis, WorkspaceCache, file_index, hit_at, references};
use crate::cli::Cli;
use crate::execute::run_on_source_stack;
use crate::fs_util::bytes_to_path;
use crate::ide::{completion, rename_spans, signature_help, symbol_kind};
use crate::jsonrpc::{arg_string, arg_u64, error, field, id_string, result};

const CAPABILITIES: &str = "{\"capabilities\":{\"textDocumentSync\":{\"openClose\":true,\"change\":1,\"save\":true},\"hoverProvider\":true,\"definitionProvider\":true,\"referencesProvider\":true,\"documentFormattingProvider\":true,\"codeActionProvider\":true,\"completionProvider\":{\"triggerCharacters\":[\".\",\":\"]},\"signatureHelpProvider\":{\"triggerCharacters\":[\"(\",\",\"]},\"documentSymbolProvider\":true,\"workspaceSymbolProvider\":true,\"renameProvider\":{\"prepareProvider\":true}},\"serverInfo\":{\"name\":\"mo\"}}";

fn read_message(reader: &mut impl BufRead) -> Option<String> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse::<u64>().ok();
        }
    }
    let length = length.filter(|&n| n <= MO_LIMIT_LSP_MESSAGE_SIZE)?;
    let mut body = vec![0; length as usize];
    reader.read_exact(&mut body).ok()?;
    String::from_utf8(body).ok()
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%')
            .then(|| rest.get(i + 1..i + 3))
            .flatten()
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match hex {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    Some(bytes_to_path(&out).into_owned())
}

fn path_to_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn offset_at(text: &str, line: u64, character: u64) -> usize {
    let mut start = 0;
    for _ in 0..line {
        match text[start..].find('\n') {
            Some(at) => start += at + 1,
            None => return text.len(),
        }
    }
    let mut units = 0;
    for (at, ch) in text[start..].char_indices() {
        if units >= character || ch == '\n' {
            return start + at;
        }
        units += ch.len_utf16() as u64;
    }
    text.len()
}

fn push_position(out: &mut String, text: &str, offset: u32) {
    let offset = text.floor_char_boundary(offset as usize);
    let line_start = text[..offset].rfind('\n').map_or(0, |at| at + 1);
    let line = text[..offset].matches('\n').count();
    let character = text[line_start..offset].encode_utf16().count();
    out.push_str(&format!("{{\"line\":{line},\"character\":{character}}}"));
}

fn push_range(out: &mut String, text: &str, start: u32, end: u32) {
    out.push_str("{\"start\":");
    push_position(out, text, start);
    out.push_str(",\"end\":");
    push_position(out, text, end);
    out.push('}');
}

enum Event {
    Client(String),
    ClientClosed,
    ExamplesDone(ExampleDone),
}

struct ExampleJob {
    path: PathBuf,
    generation: u64,
    own_text: String,
    base_by_file: BTreeMap<PathBuf, Vec<String>>,
    analysis: Arc<Analysis>,
}

struct ExampleDone {
    path: PathBuf,
    generation: u64,
    own_text: String,
    base_by_file: BTreeMap<PathBuf, Vec<String>>,
    failures: Vec<(Span, String)>,
}

fn format_diagnostic_item(text: &str, span: (u32, u32), code: &str, message: &str) -> String {
    let mut item = String::from("{\"range\":");
    push_range(&mut item, text, span.0, span.1);
    item.push_str(",\"severity\":1,\"source\":\"mo\",\"code\":");
    push_json_string(&mut item, code);
    item.push_str(",\"message\":");
    push_json_string(&mut item, message);
    item.push('}');
    item
}

fn has_examples_in_file(analysis: &Analysis, path: &Path) -> bool {
    let (Some(program), Some(file)) = (
        analysis.program.as_ref(),
        file_index(&analysis.sources, path),
    ) else {
        return false;
    };
    program.modules.modules.iter().any(|module| {
        if module.library || module.file != file {
            return false;
        }
        let tree = &module.syntax.tree;
        (0..tree.node_count()).any(|id| {
            tree.node(mo_syntax::NodeId(id as u32)).kind == mo_syntax::SyntaxKind::Examples
        })
    })
}

struct Server<'a> {
    library: Option<&'a [u8]>,
    output: &'a mut dyn Write,
    docs: BTreeMap<PathBuf, String>,
    dirty: BTreeSet<PathBuf>,
    published: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    workspace: WorkspaceCache,
    cache: BTreeMap<PathBuf, Arc<Analysis>>,
    generations: Arc<Mutex<BTreeMap<PathBuf, u64>>>,
    example_tx: mpsc::Sender<ExampleJob>,
}

impl Server<'_> {
    fn send(&mut self, message: &str) {
        let _ = write!(
            self.output,
            "Content-Length: {}\r\n\r\n{message}",
            message.len()
        );
        let _ = self.output.flush();
    }

    fn bump_generation(&self, path: &Path) -> u64 {
        let Ok(mut map) = self.generations.lock() else {
            return 0;
        };
        let entry = map.entry(path.to_path_buf()).or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }

    fn current_generation(&self, path: &Path) -> u64 {
        self.generations
            .lock()
            .ok()
            .and_then(|map| map.get(path).copied())
            .unwrap_or(0)
    }

    fn ensure_analysis(&mut self, path: &Path) {
        if !self.cache.contains_key(path) {
            let overlay: Vec<(Vec<u8>, Vec<u8>)> = self
                .docs
                .iter()
                .map(|(doc, text)| {
                    (
                        doc.as_os_str().as_encoded_bytes().to_vec(),
                        text.clone().into_bytes(),
                    )
                })
                .collect();
            let analysis = self.workspace.analyze_with_specs(
                path.as_os_str().as_encoded_bytes(),
                self.library,
                &overlay,
            );
            self.cache.insert(path.to_path_buf(), Arc::new(analysis));
        }
    }

    fn invalidate(&mut self, path: &Path) {
        let mut bumped = Vec::new();
        self.cache.retain(|owner, analysis| {
            let affected = owner == path || file_index(&analysis.sources, path).is_some();
            if affected {
                bumped.push(owner.clone());
                if self.docs.contains_key(owner) {
                    self.dirty.insert(owner.clone());
                }
            }
            !affected
        });
        for owner in bumped {
            self.bump_generation(&owner);
        }
    }

    fn emit_diagnostics(&mut self, path: &Path, mut by_file: BTreeMap<PathBuf, Vec<String>>) {
        let stale: Vec<PathBuf> = self
            .published
            .get(path)
            .into_iter()
            .flatten()
            .filter(|file| !by_file.contains_key(*file))
            .cloned()
            .collect();
        self.published
            .insert(path.to_path_buf(), by_file.keys().cloned().collect());
        for file in stale {
            by_file.insert(file, Vec::new());
        }
        for (file, items) in by_file {
            let mut message = String::from(
                "{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/publishDiagnostics\",\"params\":{\"uri\":",
            );
            push_json_string(&mut message, &path_to_uri(&file));
            message.push_str(&format!(",\"diagnostics\":[{}]}}}}", items.join(",")));
            self.send(&message);
        }
    }

    fn publish(&mut self, path: &Path) {
        self.ensure_analysis(path);
        let Some(analysis) = self.cache.get(path).cloned() else {
            return;
        };
        let mut by_file: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
        by_file.insert(path.to_path_buf(), Vec::new());
        let own_text = self.docs.get(path).cloned().unwrap_or_default();
        for diagnostic in analysis.diags.items() {
            let mut message = diagnostic.message.to_string();
            if let Some(label) = &diagnostic.primary.text {
                message.push_str(&format!(": {label}"));
            }
            if let Some(reason) = &diagnostic.reason {
                message.push_str(&format!("\n{reason}"));
            }
            let span = diagnostic.primary.span;
            let code = diagnostic.code.to_string();
            match file_text(&analysis, span.file) {
                Some((file, _)) if file != path && self.docs.contains_key(&file) => {}
                Some((file, text)) => {
                    let item =
                        format_diagnostic_item(&text, (span.start, span.end), &code, &message);
                    by_file.entry(file).or_default().push(item);
                }
                None => {
                    let item = format_diagnostic_item(&own_text, (0, 0), &code, &message);
                    by_file.entry(path.to_path_buf()).or_default().push(item);
                }
            }
        }
        if !analysis.diags.has_any() && has_examples_in_file(&analysis, path) {
            let generation = self.bump_generation(path);
            let job = ExampleJob {
                path: path.to_path_buf(),
                generation,
                own_text,
                base_by_file: by_file,
                analysis,
            };
            match self.example_tx.send(job) {
                Ok(()) => return,
                Err(err) => {
                    self.emit_diagnostics(path, err.0.base_by_file);
                    return;
                }
            }
        }
        self.emit_diagnostics(path, by_file);
    }

    fn finish_examples(&mut self, mut done: ExampleDone) {
        if !self.docs.contains_key(&done.path)
            || self.current_generation(&done.path) != done.generation
        {
            return;
        }
        let items = done.base_by_file.entry(done.path.clone()).or_default();
        for (span, message) in done.failures {
            items.push(format_diagnostic_item(
                &done.own_text,
                (span.start, span.end),
                "example",
                &message,
            ));
        }
        self.emit_diagnostics(&done.path, done.base_by_file);
    }

    fn refresh(&mut self) {
        for path in std::mem::take(&mut self.dirty) {
            if self.docs.contains_key(&path) {
                self.publish(&path);
            }
        }
    }

    fn position_request(
        &mut self,
        method: &str,
        path: &Path,
        params: Option<&JsonValue>,
    ) -> String {
        let position = field(params, "position");
        let (line, character) = (
            arg_u64(position, "line").unwrap_or(0),
            arg_u64(position, "character").unwrap_or(0),
        );
        let offset = offset_at(
            self.docs.get(path).map_or("", String::as_str),
            line,
            character,
        );
        self.ensure_analysis(path);
        let Some(analysis) = self.cache.get(path) else {
            return "null".to_string();
        };
        let Some(file) = file_index(&analysis.sources, path) else {
            return "null".to_string();
        };
        match method {
            "textDocument/completion" => return completion(analysis, file, offset as u32),
            "textDocument/signatureHelp" => {
                return signature_help(analysis, file, offset as u32)
                    .unwrap_or_else(|| "null".to_string());
            }
            _ => {}
        }
        let Some(hit) = hit_at(analysis, file, offset as u32) else {
            return "null".to_string();
        };
        match method {
            "textDocument/hover" if !hit.ty.is_empty() => {
                let mut out = String::from("{\"contents\":{\"kind\":\"markdown\",\"value\":");
                push_json_string(&mut out, &format!("```mo\n{}\n```", hit.ty));
                out.push_str("},\"range\":");
                let text = file_text(analysis, hit.span.file).map_or_else(String::new, |f| f.1);
                push_range(&mut out, &text, hit.span.start, hit.span.end);
                out.push('}');
                out
            }
            "textDocument/definition" => hit
                .definition
                .and_then(|span| location(analysis, span))
                .unwrap_or_else(|| "null".to_string()),
            "textDocument/references" => {
                let places: Vec<String> = references(analysis, &hit)
                    .into_iter()
                    .filter_map(|span| location(analysis, span))
                    .collect();
                format!("[{}]", places.join(","))
            }
            "textDocument/prepareRename" => {
                let Some(definition) = hit.definition else {
                    return "null".to_string();
                };
                let Some(source) = analysis.sources.get(definition.file) else {
                    return "null".to_string();
                };
                let name = std::str::from_utf8(
                    &source.bytes()[definition.start as usize..definition.end as usize],
                )
                .unwrap_or_default();
                let target = rename_spans(analysis, &hit, name).and_then(|spans| {
                    spans.into_iter().find(|span| {
                        span.file == file
                            && span.start <= offset as u32
                            && offset as u32 <= span.end
                    })
                });
                if let Some(span) = target {
                    let mut result = String::new();
                    let text = self.docs.get(path).map_or("", String::as_str);
                    push_range(&mut result, text, span.start, span.end);
                    result
                } else {
                    "null".to_string()
                }
            }
            "textDocument/rename" => {
                let Some(name) = arg_string(params, "newName") else {
                    return "null".to_string();
                };
                let Some(spans) = rename_spans(analysis, &hit, &name) else {
                    return "null".to_string();
                };
                let mut changes: BTreeMap<String, Vec<String>> = BTreeMap::new();
                for span in spans {
                    let Some((path, text)) = file_text(analysis, span.file) else {
                        return "null".to_string();
                    };
                    let mut edit = String::from(r#"{"range":"#);
                    push_range(&mut edit, &text, span.start, span.end);
                    edit.push_str(r#","newText":"#);
                    push_json_string(&mut edit, &name);
                    edit.push('}');
                    changes.entry(path_to_uri(&path)).or_default().push(edit);
                }
                let edits = changes
                    .into_iter()
                    .map(|(uri, edits)| {
                        let mut key = String::new();
                        push_json_string(&mut key, &uri);
                        format!("{key}:[{}]", edits.join(","))
                    })
                    .collect::<Vec<_>>();
                format!(r#"{{"changes":{{{}}}}}"#, edits.join(","))
            }
            _ => "null".to_string(),
        }
    }

    fn symbols(&mut self, path: Option<&Path>, query: &str) -> String {
        let files: Vec<_> = path.map_or_else(
            || self.docs.keys().cloned().collect(),
            |p| vec![p.to_path_buf()],
        );
        let mut symbols = BTreeSet::new();
        for file in files {
            self.ensure_analysis(&file);
            let Some(analysis) = self.cache.get(&file) else {
                continue;
            };
            let Some(program) = &analysis.program else {
                continue;
            };
            let selected = file_index(&analysis.sources, &file);
            for module in &program.modules.modules {
                if module.library || (path.is_some() && Some(module.file) != selected) {
                    continue;
                }
                for symbol in &program.interfaces.scope(module.id).symbols {
                    if !symbol.name.to_ascii_lowercase().contains(query) {
                        continue;
                    }
                    let mut out = String::from(r#"{"name":"#);
                    push_json_string(&mut out, &symbol.name);
                    out.push_str(&format!(r#","kind":{}"#, symbol_kind(symbol.decl_kind)));
                    if path.is_some() {
                        let Some((_, text)) = file_text(analysis, module.file) else {
                            continue;
                        };
                        out.push_str(r#","range":"#);
                        push_range(
                            &mut out,
                            &text,
                            symbol.declaration_span.start,
                            symbol.declaration_span.end,
                        );
                        out.push_str(r#","selectionRange":"#);
                        push_range(
                            &mut out,
                            &text,
                            symbol.name_span.start,
                            symbol.name_span.end,
                        );
                    } else {
                        let Some(location) = location(analysis, symbol.name_span) else {
                            continue;
                        };
                        out.push_str(r#","location":"#);
                        out.push_str(&location);
                    }
                    out.push('}');
                    symbols.insert(out);
                }
            }
        }
        format!("[{}]", symbols.into_iter().collect::<Vec<_>>().join(","))
    }

    fn code_actions(&mut self, path: &Path, params: Option<&JsonValue>) -> String {
        let text = self.docs.get(path).cloned().unwrap_or_default();
        let range = field(params, "range");
        let bound = |edge: &str| {
            let at = field(range, edge);
            offset_at(
                &text,
                arg_u64(at, "line").unwrap_or(0),
                arg_u64(at, "character").unwrap_or(0),
            ) as u32
        };
        let (from, to) = (bound("start"), bound("end"));
        self.ensure_analysis(path);
        let Some(analysis) = self.cache.get(path) else {
            return "null".to_string();
        };
        let file = file_index(&analysis.sources, path);
        let mut actions = Vec::new();
        for diagnostic in analysis.diags.items() {
            let at = diagnostic.primary.span;
            if Some(at.file) != file || at.end < from || at.start > to {
                continue;
            }
            for fix in &diagnostic.fixes {
                if fix.edits.iter().any(|edit| Some(edit.span.file) != file) {
                    continue;
                }
                let mut action = String::from("{\"title\":");
                let title = fix.title.as_ref().map_or_else(
                    || format!("Fix: {}", diagnostic.message),
                    ToString::to_string,
                );
                push_json_string(&mut action, &title);
                action.push_str(",\"kind\":\"quickfix\",\"edit\":{\"changes\":{");
                push_json_string(&mut action, &path_to_uri(path));
                action.push_str(":[");
                for (i, edit) in fix.edits.iter().enumerate() {
                    if i > 0 {
                        action.push(',');
                    }
                    action.push_str("{\"range\":");
                    push_range(&mut action, &text, edit.span.start, edit.span.end);
                    action.push_str(",\"newText\":");
                    push_json_string(&mut action, &edit.replacement.to_string());
                    action.push('}');
                }
                action.push_str("]}}}");
                actions.push(action);
            }
        }
        format!("[{}]", actions.join(","))
    }

    fn formatting(&self, path: &Path) -> String {
        let Some(text) = self.docs.get(path) else {
            return "null".to_string();
        };
        match crate::format::format_source_str(text) {
            Some(formatted) if formatted != *text => {
                let mut out = String::from("[{\"range\":");
                push_range(&mut out, text, 0, text.len() as u32);
                out.push_str(",\"newText\":");
                push_json_string(&mut out, &formatted);
                out.push_str("}]");
                out
            }
            _ => "null".to_string(),
        }
    }

    fn handle(&mut self, message: &str, shut_down: &mut bool) -> Option<i32> {
        let parsed = parse_json(message);
        let request = parsed.as_ref();
        let method = arg_string(request, "method")?;
        let has_id = field(request, "id").is_some();
        let id = id_string(field(request, "id"));
        let params = field(request, "params");
        let document = field(params, "textDocument");
        let path = arg_string(document, "uri")
            .and_then(|uri| uri_to_path(&uri))
            .map(|path| std::fs::canonicalize(&path).unwrap_or(path));
        let reply = match (method.as_str(), path) {
            ("initialize", _) => Some(CAPABILITIES.to_string()),
            ("shutdown", _) => {
                *shut_down = true;
                Some("null".to_string())
            }
            ("exit", _) => return Some(i32::from(!*shut_down)),
            ("textDocument/didOpen" | "textDocument/didChange", Some(path)) => {
                let text = arg_string(document, "text").or_else(|| {
                    match field(params, "contentChanges") {
                        Some(JsonValue::Array(changes)) => arg_string(changes.last(), "text"),
                        _ => None,
                    }
                });
                if let Some(text) = text {
                    self.docs.insert(path.clone(), text);
                    if method == "textDocument/didOpen" {
                        let cached: Vec<PathBuf> = self.cache.keys().cloned().collect();
                        self.cache.clear();
                        for owner in cached {
                            self.bump_generation(&owner);
                        }
                        self.dirty.extend(self.docs.keys().cloned());
                    } else {
                        self.invalidate(&path);
                        self.bump_generation(&path);
                        self.dirty.insert(path);
                    }
                }
                None
            }
            ("textDocument/didSave", Some(path)) => {
                self.invalidate(&path);
                self.dirty.insert(path);
                None
            }
            ("textDocument/didClose", Some(path)) => {
                self.docs.remove(&path);
                self.bump_generation(&path);
                self.invalidate(&path);
                for file in self.published.remove(&path).unwrap_or_default() {
                    let mut clear = String::from(
                        "{\"jsonrpc\":\"2.0\",\"method\":\"textDocument/publishDiagnostics\",\"params\":{\"uri\":",
                    );
                    push_json_string(&mut clear, &path_to_uri(&file));
                    clear.push_str(",\"diagnostics\":[]}}");
                    self.send(&clear);
                }
                None
            }
            (
                "textDocument/hover"
                | "textDocument/definition"
                | "textDocument/references"
                | "textDocument/completion"
                | "textDocument/signatureHelp"
                | "textDocument/prepareRename"
                | "textDocument/rename",
                Some(path),
            ) => Some(self.position_request(&method, &path, params)),
            ("textDocument/documentSymbol", Some(path)) => Some(self.symbols(Some(&path), "")),
            ("workspace/symbol", _) => Some(
                self.symbols(
                    None,
                    &arg_string(params, "query")
                        .unwrap_or_default()
                        .to_ascii_lowercase(),
                ),
            ),
            ("textDocument/codeAction", Some(path)) => Some(self.code_actions(&path, params)),
            ("textDocument/formatting", Some(path)) => Some(self.formatting(&path)),
            _ if has_id => {
                self.send(&error(&id, -32601, "method not found"));
                None
            }
            _ => None,
        };
        if let Some(body) = reply
            && has_id
        {
            self.send(&result(&id, &body));
        }
        None
    }
}

fn file_text(analysis: &Analysis, file: u32) -> Option<(PathBuf, String)> {
    let source = analysis.sources.get(file)?;
    let path = std::fs::canonicalize(bytes_to_path(source.path_bytes())).ok()?;
    Some((path, String::from_utf8_lossy(source.bytes()).into_owned()))
}

fn location(analysis: &Analysis, span: Span) -> Option<String> {
    let (path, text) = file_text(analysis, span.file)?;
    let mut out = String::from("{\"uri\":");
    push_json_string(&mut out, &path_to_uri(&path));
    out.push_str(",\"range\":");
    push_range(&mut out, &text, span.start, span.end);
    out.push('}');
    Some(out)
}

fn example_failures(analysis: &Analysis, path: &Path) -> Vec<(Span, String)> {
    let (Some(program), Some(file)) = (
        analysis.program.as_ref(),
        file_index(&analysis.sources, path),
    ) else {
        return Vec::new();
    };
    let config = TestConfig {
        json: true,
        jobs: std::thread::available_parallelism().map_or(1, usize::from),
        door_plan: true,
        seconds: MO_LIMIT_LSP_EXAMPLE_SECONDS,
        ..TestConfig::default()
    };
    let mut diags = DiagBag::new();
    let Some(mut selection) = mo_test::select_tests(program, &config, &mut diags) else {
        return Vec::new();
    };
    selection
        .items
        .retain(|item| item.kind == ObservationKind::Example && item.span.file == file);
    if selection.items.is_empty() {
        return Vec::new();
    }
    let mut records = Vec::new();
    let mut totals = TestTotals::default();
    let ran = run_on_source_stack(|| {
        mo_test::run_tests(
            &config,
            program,
            &analysis.sources,
            &selection,
            &mut records,
            &mut diags,
            &mut totals,
        );
    });
    if ran.is_err() {
        return Vec::new();
    }
    let mut failures: Vec<(Span, String)> = diags
        .items()
        .iter()
        .map(|interrupted| (interrupted.primary.span, interrupted.message.to_string()))
        .collect();
    for line in String::from_utf8_lossy(&records).lines() {
        let record = parse_json(line);
        let record = record.as_ref();
        let outcome = arg_string(record, "outcome").unwrap_or_default();
        if outcome.is_empty() || outcome == "passed" {
            continue;
        }
        let span = field(record, "span");
        let (Some(start), Some(end)) = (arg_u64(span, "start"), arg_u64(span, "end")) else {
            continue;
        };
        let message = match (arg_string(record, "left"), arg_string(record, "right")) {
            (Some(left), Some(right)) => format!("this example {outcome}: {left} is not {right}"),
            _ => format!("this example {outcome}"),
        };
        failures.push((Span::new(file, start as u32, end as u32), message));
    }
    failures
}

pub fn run_lsp(cli: &Cli, output: &mut dyn Write, _errors: &mut dyn Write) -> i32 {
    let (event_tx, event_rx) = mpsc::channel::<Event>();
    let client_tx = event_tx.clone();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        while let Some(message) = read_message(&mut reader) {
            if client_tx.send(Event::Client(message)).is_err() {
                break;
            }
        }
        let _ = client_tx.send(Event::ClientClosed);
    });
    let generations = Arc::new(Mutex::new(BTreeMap::<PathBuf, u64>::new()));
    let (example_tx, example_rx) = mpsc::channel::<ExampleJob>();
    let worker_gens = Arc::clone(&generations);
    let worker_tx = event_tx;
    let _ = std::thread::Builder::new()
        .name("mo-lsp-examples".to_string())
        .spawn(move || {
            while let Ok(job) = example_rx.recv() {
                let is_current = || {
                    worker_gens
                        .lock()
                        .ok()
                        .and_then(|map| map.get(&job.path).copied())
                        .unwrap_or(0)
                        == job.generation
                };
                if !is_current() {
                    continue;
                }
                let failures = example_failures(&job.analysis, &job.path);
                if !is_current() {
                    continue;
                }
                if worker_tx
                    .send(Event::ExamplesDone(ExampleDone {
                        path: job.path,
                        generation: job.generation,
                        own_text: job.own_text,
                        base_by_file: job.base_by_file,
                        failures,
                    }))
                    .is_err()
                {
                    break;
                }
            }
        });
    let mut server = Server {
        library: cli.library.as_deref(),
        output,
        docs: BTreeMap::new(),
        dirty: BTreeSet::new(),
        published: BTreeMap::new(),
        workspace: WorkspaceCache::default(),
        cache: BTreeMap::new(),
        generations,
        example_tx,
    };
    let mut shut_down = false;
    while let Ok(first) = event_rx.recv() {
        let mut batch = vec![first];
        batch.extend(event_rx.try_iter());
        for event in batch {
            match event {
                Event::Client(message) => {
                    if let Some(status) = server.handle(&message, &mut shut_down) {
                        return status;
                    }
                }
                Event::ExamplesDone(done) => server.finish_examples(done),
                Event::ClientClosed => return 1,
            }
        }
        server.refresh();
    }
    1
}
