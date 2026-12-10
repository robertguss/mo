use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mo_base::{DiagBag, Diagnostic, SourceMap, Span};
use mo_def::limits::{
    MO_LIMIT_FILE_SIZE, MO_LIMIT_FILES, MO_LIMIT_MANIFEST_SIZE, MO_LIMIT_MODULE_IMPORTS,
    MO_LIMIT_PATH_SIZE, MO_LIMIT_PROGRAM_SIZE,
};
use mo_def::{ErrorCode, HOSTOPS, PRIMS};
use mo_syntax::{DURATION_UNITS, SyntaxKind, parse_module};

use crate::abilities::{
    AbilityContext, AbilityImplementationKind, SourceAbility, check_signature_abilities,
    snake_case_name,
};
use crate::checked::{
    CheckedEntryResult, CheckedSpecKind, QueryEntryStatus, QueryInput, ServiceReply,
};
use crate::embedded::{default_embedded_library, default_library_root};
use crate::ids::{FuncSigId, ModuleId, SymRef};
use crate::infer::infer_function;
use crate::load::{
    LibraryMode, LoadOptions, LoadedModule, ModuleSet, load_program, load_program_sources,
};
use crate::modules::resolve_modules;
use crate::program::check_program;
use crate::services::{check_migration_entry, check_query_entry};
use crate::signatures::{
    check_data_recursion, json_type, prepare_signatures, resolve_expression_type,
    resolve_service_type,
};
use crate::types::{CAPABILITY_NAMES, SourceTypeKind};
use crate::{CheckStage, run_stage};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("mo-check-{prefix}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let p = self.path.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, bytes).unwrap();
        p
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn repo_str(rel: &str) -> String {
    repo_root().join(rel).to_string_lossy().into_owned()
}

fn no_lib_options() -> LoadOptions {
    LoadOptions {
        library: LibraryMode::None,
        ..LoadOptions::default()
    }
}

fn dir_lib_options(dir: PathBuf) -> LoadOptions {
    LoadOptions {
        library: LibraryMode::Directory(dir),
        ..LoadOptions::default()
    }
}

fn snapshot_diag(diag: &Diagnostic, strip_prefix: Option<&str>) -> String {
    let mut out = String::new();
    let section = diag.section.unwrap_or("-");
    out.push_str(&format!("E{:04} {section}\n", diag.code.number()));
    let push_span = |s: &mut String, span: Span| {
        s.push_str(&format!("{}:{}..{}", span.file, span.start, span.end));
    };
    let clean_text = |text: Option<&mo_base::DiagText>| -> String {
        match text {
            None => "-".to_owned(),
            Some(t) => {
                let raw = t.as_str_lossy();
                if let Some(prefix) = strip_prefix {
                    raw.strip_prefix(prefix).unwrap_or(&raw).to_owned()
                } else {
                    raw.into_owned()
                }
            }
        }
    };
    push_span(&mut out, diag.primary.span);
    out.push('\n');
    out.push_str(&diag.message.as_str_lossy());
    out.push('\n');
    out.push_str(&clean_text(diag.reason.as_ref()));
    out.push('\n');
    out.push_str(&clean_text(diag.primary.text.as_ref()));
    out.push('\n');
    for sec in &diag.secondary {
        out.push_str("secondary ");
        push_span(&mut out, sec.span);
        out.push(' ');
        out.push_str(&clean_text(sec.text.as_ref()));
        out.push('\n');
    }
    out.push_str(&format!("fixes {}\n", diag.fixes.len()));
    for fix in &diag.fixes {
        out.push_str(&clean_text(fix.title.as_ref()));
        out.push('\n');
        for edit in &fix.edits {
            push_span(&mut out, edit.span);
            out.push('\n');
            out.push('"');
            out.push_str(&edit.replacement.as_str_lossy());
            out.push_str("\"\n");
        }
    }
    out
}

fn parse_into_module(
    sources: &mut SourceMap,
    path: &str,
    bytes: &[u8],
    id: u32,
    uses: Vec<ModuleId>,
    library: bool,
) -> LoadedModule {
    let file = sources.add_bytes(path, bytes).unwrap();
    let mut diags = DiagBag::new();
    let syntax = parse_module(sources, file, &mut diags).unwrap();
    assert!(!diags.has_any(), "unexpected syntax errors in {path}");
    let header = syntax.header.as_ref().unwrap();
    let path_node = syntax.tree.node(header.path);
    let mut name = String::new();
    for (i, ch) in path_node.children.iter().enumerate() {
        if i != 0 {
            name.push('.');
        }
        let part = syntax.tree.node_text(ch.unwrap()).unwrap();
        name.push_str(std::str::from_utf8(part).unwrap());
    }
    LoadedModule {
        id: ModuleId(id),
        local_name: name.clone(),
        name,
        file,
        library,
        is_black_box_test: false,
        package: if library { None } else { Some(0) },
        uses,
        syntax: syntax.into(),
    }
}

#[test]
fn embedded_library_matches_disk_lib() {
    let embedded = default_embedded_library();
    assert!(default_library_root().is_some());

    let lib_root = repo_root().join("lib");
    let mut disk_files: Vec<(String, Vec<u8>)> = Vec::new();
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("mo") {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, fs::read(&path).unwrap()));
            }
        }
    }
    walk(&lib_root, &lib_root, &mut disk_files);
    disk_files.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    assert_eq!(
        embedded.files.len(),
        disk_files.len(),
        "embedded lib file count must equal disk lib/**/*.mo"
    );
    assert!(embedded.find("arvo/cookie.mo").is_none());
    for (emb, (rel, bytes)) in embedded.files.iter().zip(disk_files.iter()) {
        assert_eq!(emb.path, rel);
        assert_eq!(emb.bytes, bytes.as_slice());
        assert!(embedded.find(rel).is_some());
    }
    assert!(embedded.find("does-not-exist.mo").is_none());
}

#[test]
fn load_graph_matches_c() {
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let entry = repo_str("tests/check/load/main.mo");
    let set = load_program(&mut sources, &entry, &no_lib_options(), &mut diags).unwrap();
    assert!(!diags.has_any());
    assert!(set.root.ends_with("tests/check/load/"));
    assert_eq!(set.len(), 3);
    assert_eq!(sources.len(), 3);
    assert!(
        sources
            .get(1)
            .unwrap()
            .path_lossy()
            .ends_with("tests/check/load/shop/order-book.mo")
    );
    assert!(
        sources
            .get(2)
            .unwrap()
            .path_lossy()
            .ends_with("tests/check/load/shared.mo")
    );
    assert_eq!(set.order, vec![ModuleId(2), ModuleId(1), ModuleId(0)]);
    let tree = &set.modules[1].syntax.tree;
    let items = tree.node(set.modules[1].syntax.root).children[1].unwrap();
    let first_decl = tree.node(items).children[0].unwrap();
    assert_eq!(tree.node(first_decl).kind, SyntaxKind::Struct);
}

#[test]
fn load_memory_matches_c() {
    let programs: [([Option<&str>; 3], Option<ErrorCode>); 5] = [
        (
            [
                Some("module Main\nuse Json\nfn main() : Int\n Json.answer()\nend\n"),
                Some(
                    "module Json\nexpose answer\nuse Support\nfn answer() : Int\n Support.answer()\nend\n",
                ),
                Some("module Support\nexpose answer\nfn answer() : Int\n 37\nend\n"),
            ],
            None,
        ),
        (
            [
                Some("module Main\nuse Shared\n"),
                Some("module Support\n"),
                None,
            ],
            Some(ErrorCode::ModuleMissing),
        ),
        (
            [
                Some("module Main\nuse Json\n"),
                Some("module Json\nuse Main\n"),
                None,
            ],
            Some(ErrorCode::ModuleMissing),
        ),
        (
            [
                Some("module Main\nuse Support\n"),
                Some("module Support\nuse Main\n"),
                None,
            ],
            Some(ErrorCode::ModuleCycle),
        ),
        (
            [Some("module Main\n"), Some("module Main\n"), None],
            Some(ErrorCode::ModuleReserved),
        ),
    ];
    let paths = [
        "tests/check/load/main.mo",
        "memory/json.mo",
        "memory/support.mo",
    ];

    for (i, (files, expected_err)) in programs.iter().enumerate() {
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        for (j, text) in files.iter().enumerate() {
            if let Some(src) = text {
                sources.add_bytes(paths[j], src.as_bytes()).unwrap();
            }
        }
        let lib_flags = [false, i < 3, true];
        let set = load_program_sources(&mut sources, Some(&lib_flags), &mut diags);
        if let Some(code) = expected_err {
            assert!(set.is_none(), "case {i} should fail");
            assert_eq!(diags.len(), 1);
            assert_eq!(diags.items()[0].code, *code);
        } else {
            let set = set.expect("case 0 should load");
            assert!(!diags.has_any());
            assert_eq!(set.len(), 3);
            assert_eq!(set.modules[0].uses, vec![ModuleId(1)]);
            assert_eq!(set.modules[1].uses, vec![ModuleId(2)]);
            assert_eq!(set.order, vec![ModuleId(2), ModuleId(1), ModuleId(0)]);
            assert!(!set.modules[0].library && set.modules[1].library && set.modules[2].library);
            let interfaces = resolve_modules(&set, &mut diags).unwrap();
            let mut sigs = prepare_signatures(&set, &interfaces, &mut diags).unwrap();
            assert!(check_signature_abilities(
                &set,
                &interfaces,
                &mut sigs,
                &mut diags
            ));
            assert!(!diags.has_any());
        }
    }
}

#[test]
fn interfaces_matches_c() {
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let entry = repo_str("tests/check/interfaces/main.mo");
    let lib = repo_root().join("tests/check/library");
    let set = load_program(&mut sources, &entry, &dir_lib_options(lib), &mut diags).unwrap();
    assert!(!diags.has_any());
    assert_eq!(set.len(), 3);
    assert_eq!(set.modules[1].name, "LibSupport.Extra");
    assert!(set.modules[1].library && !set.modules[0].library && !set.modules[2].library);
    assert_eq!(set.modules[0].uses, vec![ModuleId(2)]);

    let names = resolve_modules(&set, &mut diags).unwrap();
    assert!(!diags.has_any());
    let scope = names.scope(ModuleId(0));
    assert_eq!(scope.aliases.len(), 1);
    assert_eq!(scope.aliases[0].name, "Money");
    assert_eq!(scope.imported.len(), 5);
    let expected = ["Choice", "Done", "Money", "Ready", "total"];
    for (imp, want) in scope.imported.iter().zip(expected.iter()) {
        assert_eq!(imp.name, *want);
    }
    let money_sym = names.symbol(scope.imported[2].symbol);
    assert!(money_sym.exported && !money_sym.insides);
    let choice_sym = names.symbol(scope.imported[0].symbol);
    assert!(choice_sym.insides);
    let done_sym = names.symbol(scope.imported[1].symbol);
    let owner_scope = names.scope(done_sym.module);
    assert_eq!(
        owner_scope.symbol(done_sym.owner.unwrap()).decl_kind,
        SyntaxKind::Enum
    );
    assert_eq!(scope.imported[4].count, 2);
    let total_mod = scope.imported[4].symbol.module;
    let total_idx = scope.imported[4].symbol.symbol.index();
    let total0 = &names.scope(total_mod).symbols[total_idx];
    let total1 = &names.scope(total_mod).symbols[total_idx + 1];
    assert_eq!(total0.decl_kind, SyntaxKind::Fn);
    assert_eq!(total1.decl_kind, SyntaxKind::Fn);
    assert_eq!(
        names.scope(total_mod).symbol(total0.receiver.unwrap()).name,
        "Money"
    );
    assert_eq!(
        names.scope(total_mod).symbol(total1.receiver.unwrap()).name,
        "Line"
    );
    assert_eq!(choice_sym.cases.len(), 2);
    assert_eq!(owner_scope.symbol(choice_sym.cases[0]).name, "Ready");
    assert_eq!(owner_scope.symbol(choice_sym.cases[1]).name, "Done");
    assert_eq!(
        owner_scope.find_symbol_index(b"Money"),
        Some(scope.imported[2].symbol.symbol)
    );
    assert_eq!(owner_scope.find_symbol_index(b"MoneyX"), None);
    assert_eq!(owner_scope.find_symbol_index(b"Mon"), None);
}

#[test]
fn corpus_diagnostics_byte_for_byte() {
    #[derive(Clone, Copy)]
    enum Phase {
        Loading,
        Interfaces,
        Signatures,
        Bodies,
        Program,
    }
    let cases: &[(&str, &str, Phase)] = &[
        ("e0025-and/main.mo", "e0025-and.diag", Phase::Loading),
        ("e0025-not/main.mo", "e0025-not.diag", Phase::Loading),
        (
            "e0025-or-lambda/main.mo",
            "e0025-or-lambda.diag",
            Phase::Loading,
        ),
        (
            "e0025-or-assign/main.mo",
            "e0025-or-assign.diag",
            Phase::Loading,
        ),
        ("e0034/main.mo", "e0034.diag", Phase::Loading),
        ("e0035/main.mo", "e0035.diag", Phase::Loading),
        ("e0036/main.mo", "e0036.diag", Phase::Loading),
        ("e0037/json.mo", "e0037.diag", Phase::Loading),
        ("e0038.mo", "e0038.diag", Phase::Interfaces),
        (
            "e0038-import-repeat.mo",
            "e0038-import-repeat.diag",
            Phase::Interfaces,
        ),
        ("e0039.mo", "e0039.diag", Phase::Interfaces),
        ("e0040.mo", "e0040.diag", Phase::Interfaces),
        ("e0041.mo", "e0041.diag", Phase::Interfaces),
        ("e0042.mo", "e0042.diag", Phase::Interfaces),
        ("e0043.mo", "e0043.diag", Phase::Interfaces),
        ("e0044.mo", "e0044.diag", Phase::Interfaces),
        ("e0045.mo", "e0045.diag", Phase::Interfaces),
        ("e0045-network.mo", "e0045-network.diag", Phase::Interfaces),
        ("e0046.mo", "e0046.diag", Phase::Interfaces),
        ("e0047.mo", "e0047.diag", Phase::Interfaces),
        ("e0048.mo", "e0048.diag", Phase::Signatures),
        ("e0049.mo", "e0049.diag", Phase::Signatures),
        ("e0050.mo", "e0050.diag", Phase::Bodies),
        ("e0050-len.mo", "e0050-len.diag", Phase::Bodies),
        ("e0050-length.mo", "e0050-length.diag", Phase::Bodies),
        ("e0051.mo", "e0051.diag", Phase::Bodies),
        ("e0051-var.mo", "e0051-var.diag", Phase::Bodies),
        ("e0051-new-name.mo", "e0051-new-name.diag", Phase::Bodies),
        ("e0051-lambda.mo", "e0051-lambda.diag", Phase::Bodies),
        ("e0052.mo", "e0052.diag", Phase::Bodies),
        ("e0053.mo", "e0053.diag", Phase::Bodies),
        ("e0054.mo", "e0054.diag", Phase::Bodies),
        (
            "e0054-tuple-part.mo",
            "e0054-tuple-part.diag",
            Phase::Bodies,
        ),
        ("e0055.mo", "e0055.diag", Phase::Bodies),
        ("e0056.mo", "e0056.diag", Phase::Bodies),
        ("e0057.mo", "e0057.diag", Phase::Bodies),
        ("e0058.mo", "e0058.diag", Phase::Bodies),
        ("e0059.mo", "e0059.diag", Phase::Bodies),
        ("e0060.mo", "e0060.diag", Phase::Bodies),
        ("e0061.mo", "e0061.diag", Phase::Bodies),
        ("e0062.mo", "e0062.diag", Phase::Signatures),
        ("e0063.mo", "e0063.diag", Phase::Bodies),
        ("e0064.mo", "e0064.diag", Phase::Bodies),
        ("e0065.mo", "e0065.diag", Phase::Bodies),
        ("e0066.mo", "e0066.diag", Phase::Signatures),
        ("e0067.mo", "e0067.diag", Phase::Bodies),
        ("e0068.mo", "e0068.diag", Phase::Bodies),
        ("e0069.mo", "e0069.diag", Phase::Bodies),
        ("e0070.mo", "e0070.diag", Phase::Bodies),
        ("e0070-network.mo", "e0070-network.diag", Phase::Bodies),
        ("e0071.mo", "e0071.diag", Phase::Bodies),
        ("e0072.mo", "e0072.diag", Phase::Bodies),
        ("e0073.mo", "e0073.diag", Phase::Bodies),
        ("e0074.mo", "e0074.diag", Phase::Bodies),
        ("e0074-or-result.mo", "e0074-or-result.diag", Phase::Bodies),
        ("e0075.mo", "e0075.diag", Phase::Bodies),
        ("e0075-bool.mo", "e0075-bool.diag", Phase::Bodies),
        ("e0076.mo", "e0076.diag", Phase::Bodies),
        ("e0077.mo", "e0077.diag", Phase::Bodies),
        ("e0078.mo", "e0078.diag", Phase::Bodies),
        (
            "e0091-process-message.mo",
            "e0091-process-message.diag",
            Phase::Program,
        ),
        ("e0079.mo", "e0079.diag", Phase::Program),
        (
            "e0079-connection.mo",
            "e0079-connection.diag",
            Phase::Program,
        ),
        ("e0079-database.mo", "e0079-database.diag", Phase::Program),
        ("e0080.mo", "e0080.diag", Phase::Program),
        ("e0081.mo", "e0081.diag", Phase::Signatures),
        ("e0082.mo", "e0082.diag", Phase::Signatures),
        ("e0083.mo", "e0083.diag", Phase::Program),
        ("e0084.mo", "e0084.diag", Phase::Signatures),
        ("e0085.mo", "e0085.diag", Phase::Program),
        ("e0086.mo", "e0086.diag", Phase::Program),
        ("e0087.mo", "e0087.diag", Phase::Program),
        ("e0087-ambiguous.mo", "e0087-ambiguous.diag", Phase::Program),
        ("e0088.mo", "e0088.diag", Phase::Program),
        ("e0089.mo", "e0089.diag", Phase::Program),
        ("e0090.mo", "e0090.diag", Phase::Bodies),
        ("e0091.mo", "e0091.diag", Phase::Program),
        ("e0092.mo", "e0092.diag", Phase::Program),
        ("e0093.mo", "e0093.diag", Phase::Program),
        ("e0094.mo", "e0094.diag", Phase::Bodies),
        ("e0095.mo", "e0095.diag", Phase::Bodies),
        ("e0096/main.mo", "e0096.diag", Phase::Loading),
        ("e0097/main.mo", "e0097.diag", Phase::Loading),
        ("e0098.mo", "e0098.diag", Phase::Bodies),
        ("e0412.mo", "e0412.diag", Phase::Bodies),
        ("e1103.mo", "e1103.diag", Phase::Bodies),
    ];

    let root = repo_root();
    let prefix = format!("{}/", root.to_string_lossy());
    let mut failures = Vec::new();

    for &(input, expected_file, phase) in cases {
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        let input_path = root.join("tests/check/diagnostics").join(input);
        let input_str = input_path.to_string_lossy().into_owned();

        match phase {
            Phase::Loading => {
                if load_program(&mut sources, &input_str, &no_lib_options(), &mut diags).is_some() {
                    failures.push(format!("{input}: expected loading failure"));
                    continue;
                }
            }
            Phase::Interfaces | Phase::Signatures | Phase::Bodies | Phase::Program => {
                let bytes0 = fs::read(&input_path).unwrap();
                let second_rel = if input == "e0047.mo" {
                    "tests/check/interfaces/hidden.mo"
                } else {
                    "tests/check/interfaces/money.mo"
                };
                let bytes1 = fs::read(root.join(second_rel)).unwrap();
                let mut m0 =
                    parse_into_module(&mut sources, &input_str, &bytes0, 0, Vec::new(), false);
                let use_count = m0
                    .syntax
                    .header
                    .as_ref()
                    .map_or(0, |h| m0.syntax.tree.node(h.uses).children.len());
                m0.uses = vec![ModuleId(1); use_count];
                let include_second = !(matches!(phase, Phase::Program) && use_count == 0);
                let mut modules = vec![m0];
                if include_second {
                    let m1 =
                        parse_into_module(&mut sources, second_rel, &bytes1, 1, Vec::new(), false);
                    modules.push(m1);
                }
                let order = if modules.len() == 2 {
                    vec![ModuleId(1), ModuleId(0)]
                } else {
                    vec![ModuleId(0)]
                };
                let set = ModuleSet {
                    root: String::new(),
                    root_bytes: Vec::new(),
                    modules,
                    order,
                    manifests: Vec::new(),
                    packages: Vec::new(),
                    arena_remaining: 64 << 20,
                };
                match phase {
                    Phase::Program => {
                        if check_program(Some(&sources), set, &mut diags).is_some() {
                            failures.push(format!("{input}: expected program failure"));
                            continue;
                        }
                    }
                    Phase::Interfaces => {
                        if resolve_modules(&set, &mut diags).is_some() {
                            failures.push(format!("{input}: expected interface failure"));
                            continue;
                        }
                    }
                    Phase::Signatures => {
                        let Some(names) = resolve_modules(&set, &mut diags) else {
                            failures.push(format!("{input}: interfaces failed unexpectedly"));
                            continue;
                        };
                        if prepare_signatures(&set, &names, &mut diags).is_none() {
                        } else {
                            failures.push(format!("{input}: expected signature failure"));
                            continue;
                        }
                    }
                    Phase::Bodies => {
                        let Some(names) = resolve_modules(&set, &mut diags) else {
                            failures.push(format!("{input}: interfaces failed unexpectedly"));
                            continue;
                        };
                        let Some(mut sigs) = prepare_signatures(&set, &names, &mut diags) else {
                            failures.push(format!("{input}: signatures failed unexpectedly"));
                            continue;
                        };
                        let mut arena_rem = 64 << 20;
                        let count = sigs.functions.len();
                        for j in 0..count {
                            if sigs.functions[j].function.module == ModuleId(0)
                                && infer_function(
                                    &set,
                                    &names,
                                    &mut sigs,
                                    FuncSigId(j as u32),
                                    &mut diags,
                                    &mut arena_rem,
                                )
                                .is_none()
                            {
                                break;
                            }
                        }
                    }
                    Phase::Loading => {}
                }
            }
        }

        if diags.len() != 1 || diags.dropped() != 0 {
            failures.push(format!(
                "{input}: expected 1 diagnostic, got {} (dropped {}): {:?}",
                diags.len(),
                diags.dropped(),
                diags
                    .items()
                    .iter()
                    .map(|d| (d.code, d.message.as_str_lossy().into_owned()))
                    .collect::<Vec<_>>()
            ));
            continue;
        }
        let actual = snapshot_diag(&diags.items()[0], Some(&prefix));
        let expected =
            fs::read_to_string(root.join("tests/check/diagnostics").join(expected_file)).unwrap();
        if actual != expected {
            failures.push(format!(
                "{input}: snapshot mismatch\n--- expected ---\n{expected}--- actual ---\n{actual}"
            ));
        }
    }

    let mut disk_diags: Vec<String> = fs::read_dir(root.join("tests/check/diagnostics"))
        .unwrap()
        .filter_map(|e| {
            let name = e.ok()?.file_name().to_string_lossy().into_owned();
            name.ends_with(".diag").then_some(name)
        })
        .collect();
    disk_diags.sort();
    for name in &disk_diags {
        if !cases.iter().any(|(_, exp, _)| *exp == name) {
            failures.push(format!(
                "{name}: missing from corpus_diagnostics_byte_for_byte"
            ));
        }
    }
    assert_eq!(disk_diags.len(), 86, "expected 86 .diag snapshot files");
    assert!(
        failures.is_empty(),
        "{} diagnostic snapshot failures:\n\n{}",
        failures.len(),
        failures.join("\n====================\n")
    );
}

#[test]
fn samples_pass_embedded_and_disk_library() {
    let files = [
        "account",
        "expenses",
        "find",
        "greet",
        "inventory",
        "job-queue",
        "json-query",
        "kv",
        "notes-tool",
        "rate-limit",
        "todo",
        "wc",
    ];
    let lib_dir = repo_root().join("lib");
    for name in files {
        let entry = repo_str(&format!("examples/{name}.mo"));
        for options in [LoadOptions::default(), dir_lib_options(lib_dir.clone())] {
            let out = run_stage(&entry, &options, CheckStage::Full);
            assert!(
                out.ok(),
                "sample {name} failed: {:?}",
                out.diags
                    .items()
                    .first()
                    .map(|d| (&d.code, d.message.as_str_lossy().into_owned()))
            );
            let prog = out.program.expect("full stage must produce CheckedProgram");
            assert!(!prog.modules.modules.is_empty());
            assert!(!prog.functions.is_empty());
        }
    }
}

#[test]
fn confined_files_and_nonblocking_fifo() {
    let ws = TempDir::new("confined");
    let outside = ws.write("outside/other.mo", b"module Other\n");
    let entry = ws.write("root/main.mo", b"module Main\nuse Other\n");
    let linked = ws.join("root/other.mo");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, &linked).unwrap();
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        assert!(
            load_program(
                &mut sources,
                entry.to_str().unwrap(),
                &no_lib_options(),
                &mut diags
            )
            .is_none()
        );
        assert_eq!(diags.len(), 1);
        assert_eq!(diags.items()[0].code, ErrorCode::ModuleOutsideRoot);
        assert_eq!(sources.len(), 1);

        fs::remove_file(&linked).unwrap();
        std::os::unix::fs::symlink("/dev/null", &linked).unwrap();
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        assert!(
            load_program(
                &mut sources,
                entry.to_str().unwrap(),
                &no_lib_options(),
                &mut diags
            )
            .is_none()
        );
        assert_eq!(diags.len(), 1);
        assert_eq!(diags.items()[0].code, ErrorCode::ModuleOutsideRoot);

        fs::remove_file(&linked).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(&linked)
            .status()
            .unwrap();
        assert!(status.success());
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        assert!(
            load_program(
                &mut sources,
                entry.to_str().unwrap(),
                &no_lib_options(),
                &mut diags
            )
            .is_none()
        );
        assert_eq!(diags.len(), 1);
        assert_eq!(diags.items()[0].code, ErrorCode::ModuleMissing);

        fs::remove_file(&linked).unwrap();
        fs::write(&linked, b"module Other\n").unwrap();
        let normalized = format!("{}//.//main.mo", ws.join("root").to_string_lossy());
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        let set = load_program(&mut sources, &normalized, &no_lib_options(), &mut diags).unwrap();
        assert_eq!(set.len(), 2);
        assert_eq!(
            sources.get(0).unwrap().path_lossy(),
            entry.to_string_lossy()
        );

        fs::remove_file(&entry).unwrap();
        let target = ws.write("outside/main.mo", b"module Main\nuse Other\n");
        std::os::unix::fs::symlink(&target, &entry).unwrap();
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        let set = load_program(
            &mut sources,
            entry.to_str().unwrap(),
            &no_lib_options(),
            &mut diags,
        );
        assert!(set.is_some() && !diags.has_any());
    }
}

#[test]
fn library_roots_and_reserved_collisions() {
    let ws = TempDir::new("roots");
    let entry = ws.write("main.mo", b"module Main\nuse Helper\n");
    let helper = ws.write("helper.mo", b"module Helper\nanswer = 1\n");
    let library = ws.join("lib");

    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    assert!(
        load_program(
            &mut sources,
            entry.to_str().unwrap(),
            &dir_lib_options(library.clone()),
            &mut diags,
        )
        .is_none()
    );
    assert_eq!(diags.len(), 1);
    assert_eq!(diags.items()[0].code, ErrorCode::LibraryUnreadable);

    let support = ws.write("lib/support.mo", b"module Support\nuse Helper\n");
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    assert!(
        load_program(
            &mut sources,
            entry.to_str().unwrap(),
            &dir_lib_options(library.clone()),
            &mut diags,
        )
        .is_none()
    );
    assert_eq!(diags.len(), 1);
    assert_eq!(diags.items()[0].code, ErrorCode::ModuleMissing);
    assert_eq!(diags.items()[0].primary.span.file, 1);

    let lib_helper = ws.write("lib/helper.mo", b"module Helper\nanswer = 2\n");
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let set = load_program(
        &mut sources,
        entry.to_str().unwrap(),
        &dir_lib_options(library.clone()),
        &mut diags,
    )
    .unwrap();
    assert!(!diags.has_any());
    let main_target = set.modules[0].uses[0];
    assert!(set.module(main_target).library);
    assert_eq!(set.modules[2].uses[0], main_target);

    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let set = load_program(
        &mut sources,
        support.to_str().unwrap(),
        &dir_lib_options(library.clone()),
        &mut diags,
    )
    .unwrap();
    assert_eq!(set.len(), 2);
    assert!(set.modules[0].library && set.modules[1].library);
    assert_eq!(set.modules[0].name, "Support");
    assert_eq!(set.modules[1].name, "Helper");

    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    assert!(
        load_program(
            &mut sources,
            helper.to_str().unwrap(),
            &dir_lib_options(library.clone()),
            &mut diags,
        )
        .is_none()
    );
    assert_eq!(diags.len(), 1);
    assert_eq!(diags.items()[0].code, ErrorCode::ModuleReserved);

    fs::write(&lib_helper, b"module Wrong\n").unwrap();
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    assert!(
        load_program(
            &mut sources,
            entry.to_str().unwrap(),
            &dir_lib_options(library),
            &mut diags,
        )
        .is_none()
    );
    assert_eq!(diags.len(), 1);
    assert_eq!(diags.items()[0].code, ErrorCode::ModuleName);
}

#[test]
fn loading_labels_cycles_mismatch_and_long_path() {
    let ws = TempDir::new("labels");
    let entry = ws.write("main.mo", b"module Main\nuse Second\n");
    ws.write("second.mo", b"module Second\nuse Third\n");
    ws.write("third.mo", b"module Third\nuse Main\n");

    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    assert!(
        load_program(
            &mut sources,
            entry.to_str().unwrap(),
            &no_lib_options(),
            &mut diags
        )
        .is_none()
    );
    assert_eq!(diags.len(), 1);
    let diag = &diags.items()[0];
    assert_eq!(diag.code, ErrorCode::ModuleCycle);
    assert_eq!(diag.primary.span.file, 2);
    assert_eq!(diag.primary.span.start, 17);
    assert_eq!(diag.primary.text.as_ref().unwrap().as_str_lossy(), "Main");
    assert_eq!(diag.secondary.len(), 2);
    assert_eq!(diag.secondary[0].span.file, 0);
    assert_eq!(
        diag.secondary[0].text.as_ref().unwrap().as_str_lossy(),
        "Second"
    );
    assert_eq!(diag.secondary[1].span.file, 1);
    assert_eq!(
        diag.secondary[1].text.as_ref().unwrap().as_str_lossy(),
        "Third"
    );

    fs::write(&entry, b"module Main\nuse XmlReader\n").unwrap();
    let xml = ws.write("xml-reader.mo", b"module XMLReader\n");
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    assert!(
        load_program(
            &mut sources,
            entry.to_str().unwrap(),
            &no_lib_options(),
            &mut diags
        )
        .is_none()
    );
    assert_eq!(diags.len(), 1);
    assert_eq!(diags.items()[0].code, ErrorCode::ModuleName);
    assert_eq!(diags.items()[0].secondary.len(), 1);
    assert_eq!(diags.items()[0].secondary[0].span.file, 1);
    assert_eq!(diags.items()[0].secondary[0].span.start, 7);

    fs::remove_file(&xml).unwrap();
    let mut long_use = String::from("module Main\nuse ");
    for _ in 0..(MO_LIMIT_PATH_SIZE - 2) {
        long_use.push('A');
    }
    long_use.push('\n');
    fs::write(&entry, long_use.as_bytes()).unwrap();
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    assert!(
        load_program(
            &mut sources,
            entry.to_str().unwrap(),
            &no_lib_options(),
            &mut diags
        )
        .is_none()
    );
    assert_eq!(diags.len(), 1);
    assert_eq!(diags.items()[0].code, ErrorCode::PathTooLong);
    assert_eq!(diags.items()[0].primary.span.start, 16);
}

#[test]
fn independent_errors_and_name_rules_with_fixes() {
    let mut sources = SourceMap::new();
    let first = "module Main\nzeta = 1\nzeta = 2\nalpha = 1\nalpha = 2\n";
    let second = "module Elsewhere\nexpose missing\n";
    let m0 = parse_into_module(
        &mut sources,
        "main.mo",
        first.as_bytes(),
        0,
        Vec::new(),
        false,
    );
    let m1 = parse_into_module(
        &mut sources,
        "elsewhere.mo",
        second.as_bytes(),
        1,
        Vec::new(),
        false,
    );
    let set = ModuleSet {
        root: String::new(),
        root_bytes: Vec::new(),
        modules: vec![m0, m1],
        order: vec![ModuleId(0), ModuleId(1)],
        manifests: Vec::new(),
        packages: Vec::new(),
        arena_remaining: mo_def::limits::MO_CLI_CHECK_SIZE as usize,
    };
    let mut diags = DiagBag::new();
    assert!(resolve_modules(&set, &mut diags).is_none());
    assert_eq!(diags.len(), 3);
    assert_eq!(diags.items()[0].code, ErrorCode::NameClash);
    assert_eq!(
        diags.items()[0].primary.span.start as usize,
        first.find("zeta = 2").unwrap()
    );
    assert_eq!(
        diags.items()[1].primary.span.start as usize,
        first.find("alpha = 2").unwrap()
    );
    assert_eq!(diags.items()[2].code, ErrorCode::ExposeName);
    assert_eq!(diags.items()[2].primary.span.file, 1);

    let money = "module Money\nexpose Choice(..), Money\nenum Choice\n Ready\n Done\nend\nstruct Money\n value: Int\nend\n";
    for imports in ["Ready", "Ready, Choice", "Choice, Ready"] {
        let input = format!("module Main\nuse Money{{{imports}}}\n");
        let mut s = SourceMap::new();
        let m0 = parse_into_module(
            &mut s,
            "main.mo",
            input.as_bytes(),
            0,
            vec![ModuleId(1)],
            false,
        );
        let m1 = parse_into_module(&mut s, "money.mo", money.as_bytes(), 1, Vec::new(), false);
        let set = ModuleSet {
            root: String::new(),
            root_bytes: Vec::new(),
            modules: vec![m0, m1],
            order: vec![ModuleId(1), ModuleId(0)],
            manifests: Vec::new(),
            packages: Vec::new(),
            arena_remaining: mo_def::limits::MO_CLI_CHECK_SIZE as usize,
        };
        let mut d = DiagBag::new();
        assert!(resolve_modules(&set, &mut d).is_none());
        assert_eq!(d.len(), 1);
        assert_eq!(d.items()[0].code, ErrorCode::ImportCase);
        assert_eq!(d.items()[0].fixes.len(), 1);
        let edit = &d.items()[0].fixes[0].edits[0];
        let mut fixed = String::new();
        fixed.push_str(&input[..edit.span.start as usize]);
        fixed.push_str(&edit.replacement.as_str_lossy());
        fixed.push_str(&input[edit.span.end as usize..]);

        let mut s2 = SourceMap::new();
        let fm0 = parse_into_module(
            &mut s2,
            "fixed.mo",
            fixed.as_bytes(),
            0,
            vec![ModuleId(1)],
            false,
        );
        let fm1 = parse_into_module(&mut s2, "money.mo", money.as_bytes(), 1, Vec::new(), false);
        let fset = ModuleSet {
            root: String::new(),
            root_bytes: Vec::new(),
            modules: vec![fm0, fm1],
            order: vec![ModuleId(1), ModuleId(0)],
            manifests: Vec::new(),
            packages: Vec::new(),
            arena_remaining: mo_def::limits::MO_CLI_CHECK_SIZE as usize,
        };
        let mut d2 = DiagBag::new();
        assert!(resolve_modules(&fset, &mut d2).is_some() && !d2.has_any());
    }
}

#[test]
fn function_signatures_and_native_table_parity() {
    let text = "module Main\n\
                fn identity(value: T) : T\n  value\nend\n\
                fn other(value: T) : T\n  value\nend\n\
                fn visit(value: fn(Int))\n  value(1)\nend\n";
    let mut sources = SourceMap::new();
    let m0 = parse_into_module(
        &mut sources,
        "main.mo",
        text.as_bytes(),
        0,
        Vec::new(),
        false,
    );
    let set = ModuleSet {
        root: String::new(),
        root_bytes: Vec::new(),
        modules: vec![m0],
        order: vec![ModuleId(0)],
        manifests: Vec::new(),
        packages: Vec::new(),
        arena_remaining: mo_def::limits::MO_CLI_CHECK_SIZE as usize,
    };
    let mut diags = DiagBag::new();
    let interfaces = resolve_modules(&set, &mut diags).unwrap();
    let sigs = prepare_signatures(&set, &interfaces, &mut diags).unwrap();
    assert!(!diags.has_any());
    assert_eq!(sigs.functions.len(), 3);

    let id_ty = sigs.types.get(sigs.functions[0].ty.unwrap());
    assert_eq!(
        interfaces.symbol(sigs.functions[0].function).name,
        "identity"
    );
    assert_eq!(id_ty.kind, SourceTypeKind::Function);
    assert_eq!(id_ty.arguments.len(), 2);
    assert_eq!(
        sigs.types.get(id_ty.arguments[0]).kind,
        SourceTypeKind::Parameter
    );
    assert_eq!(sigs.types.get(id_ty.arguments[0]).name, "T");
    assert_eq!(id_ty.arguments[0], id_ty.arguments[1]);

    let other_ty = sigs.types.get(sigs.functions[1].ty.unwrap());
    assert_ne!(other_ty.arguments[0], id_ty.arguments[0]);
    assert_eq!(other_ty.arguments[0], other_ty.arguments[1]);

    let visit_ty = sigs.types.get(sigs.functions[2].ty.unwrap());
    let cb_ty = sigs.types.get(visit_ty.arguments[0]);
    assert_eq!(cb_ty.kind, SourceTypeKind::Function);
    assert_eq!(sigs.types.get(cb_ty.arguments[1]).name, "Unit");
    assert_eq!(cb_ty.arguments[1], visit_ty.arguments[1]);

    assert_eq!(
        sigs.native.len(),
        PRIMS.len() + HOSTOPS.len() + 1 + DURATION_UNITS.len()
    );
    let (_, in_mem) = sigs.find_native("Sqlite", "in_memory").unwrap();
    assert_eq!(in_mem.qualified, "Sqlite.fake");
    assert!(in_mem.spec_only);
    for unit in DURATION_UNITS {
        let singular = &unit[..unit.len() - 1];
        let (_, dur) = sigs.find_native("Int", singular).unwrap();
        assert_eq!(dur.qualified, format!("Int.{unit}"));
        assert!(!dur.spec_only);
    }
    let (_, set_empty) = sigs.find_native("Set", "empty").unwrap();
    assert_eq!(sigs.types.get(set_empty.ty).kind, SourceTypeKind::Named);
    assert_eq!(sigs.types.get(set_empty.ty).name, "Set");
    let (_, bytes_empty) = sigs.find_native("Bytes", "empty").unwrap();
    assert_eq!(sigs.types.get(bytes_empty.ty).kind, SourceTypeKind::Named);
    assert_eq!(sigs.types.get(bytes_empty.ty).name, "Bytes");
}

#[test]
fn native_library_members_resolve_under_an_import_alias() {
    let ws = TempDir::new("native-alias");
    let entry = ws.write(
        "main.mo",
        b"module Main\nuse Sqlite as Db\ntest \"open a database\"\n  _db = Db.in_memory()\n  assert 1 == 1\nend\n",
    );
    let out = run_stage(
        entry.to_str().unwrap(),
        &LoadOptions::default(),
        CheckStage::Full,
    );
    assert!(out.ok(), "{:?}", out.diags.items());
}

#[test]
fn package_prefixes_and_root_overrides_match_declared_keys() {
    let ws = TempDir::new("package-prefixes");
    let entry = ws.write(
        "app/main.mo",
        b"module Main\nuse AB.Helper\nuse Other as Extra\nfn main() : Int\n  Helper.value() + Extra.value()\nend\n",
    );
    ws.write(
        "app/mo.toml",
        b"[dependencies]\na-b = { path = \"../first\" }\nother = { path = \"../empty\" }\nlocal = { path = \"../local\" }\n",
    );
    ws.write("empty/mo.toml", b"[package]\nname = \"empty\"\n");
    ws.write(
        "first/mo.toml",
        b"[dependencies]\nlocal = { git = \"https://example.invalid/local\", version = \"1.0.0\" }\n",
    );
    ws.write(
        "first/helper.mo",
        b"module Helper\nexpose value\nuse Value\nfn value() : Int\n  Value.value()\nend\n",
    );
    ws.write(
        "first/other.mo",
        b"module Other\nexpose value\nfn value() : Int\n  5\nend\n",
    );
    ws.write(
        "local/value.mo",
        b"module Value\nexpose value\nfn value() : Int\n  6\nend\n",
    );
    let out = run_stage(
        entry.to_str().unwrap(),
        &LoadOptions::default(),
        CheckStage::Full,
    );
    assert!(out.ok(), "{:?}", out.diags.items());
}

#[test]
fn disk_and_bundle_manifests_enforce_the_same_size_limit() {
    let ws = TempDir::new("manifest-size");
    let main = b"module Main\nfn main() : Int\n  42\nend\n";
    let entry = ws.write("main.mo", main);
    let options = no_lib_options();
    let limit = MO_LIMIT_MANIFEST_SIZE as usize;
    let mut manifest = b"[package]\nname = \"manifest-size\"\n".to_vec();
    manifest.resize(limit + 1, b'\n');
    for length in [limit, limit + 1] {
        let bytes = &manifest[..length];
        ws.write("mo.toml", bytes);
        let disk = run_stage(entry.to_str().unwrap(), &options, CheckStage::Full);

        let mut sources = SourceMap::new();
        sources.add_bytes("main.mo", main).unwrap();
        sources.add_bytes("mo.toml", bytes).unwrap();
        let mut bundle_diags = DiagBag::new();
        let bundle = crate::load_bundle_with_library(&mut sources, &options, &mut bundle_diags);

        if length == limit {
            assert!(disk.ok(), "{:?}", disk.diags.items());
            assert!(
                bundle.is_some() && !bundle_diags.has_any(),
                "{:?}",
                bundle_diags.items()
            );
        } else {
            assert!(!disk.ok());
            assert!(bundle.is_none());
            for bag in [&disk.diags, &bundle_diags] {
                assert_eq!(bag.len(), 1, "{:?}", bag.items());
                let diag = &bag.items()[0];
                assert_eq!(diag.code, ErrorCode::PackageManifest);
                assert_eq!(diag.message.as_str_lossy(), "mo.toml exceeds 64 KiB");
            }
        }
    }
}

#[test]
fn package_manifests_full_parity() {
    let ws = TempDir::new("manifest");
    ws.write(
        "dep_leaf/leaf-mod.mo",
        b"module LeafMod\nexpose leaf_val\nfn leaf_val() : Int\n  10\nend\n",
    );
    ws.write(
        "dep_lib/lib/lib-pkg.mo",
        b"module LibPkg\nexpose lib_val\nfn lib_val() : Int\n  20\nend\n",
    );
    ws.write(
        "dep_src/mo.toml",
        b"# transitive\n[package]\nname = \"dep-src\"\nversion = \"0.1.0\"\n[dependencies]\nleaf = { path = \"../dep_leaf\" }\n",
    );
    ws.write(
        "dep_src/src/alpha.mo",
        b"module Alpha\nexpose alpha_val\nuse Alpha.Sub\nuse LeafMod\nfn alpha_val() : Int\n  Sub.sub_val() + LeafMod.leaf_val()\nend\n",
    );
    ws.write(
        "dep_src/src/alpha/sub.mo",
        b"module Alpha.Sub\nexpose sub_val\nfn sub_val() : Int\n  5\nend\n",
    );
    ws.write(
        "dep_custom/custom/custom-mod.mo",
        b"module CustomMod\nexpose custom_val\nfn custom_val() : Int\n  7\nend\n",
    );

    let manifest = ws.write(
        "app/mo.toml",
        b"# app\n[package]\nname = \"my-app\"\n\n[dependencies]\n\
          alpha = { path = \"../dep_src\" } # inline\n\
          lib_pkg = { path = \"../dep_lib\" }\n\
          custom = { path = \"../dep_custom\", src = \"custom\" }\n",
    );
    ws.write(
        "app/cmd/local-helper.mo",
        b"module LocalHelper\nexpose local_val\nfn local_val() : Int\n  1\nend\n",
    );
    let entry = ws.write(
        "app/cmd/main.mo",
        b"module Main\nuse Alpha\nuse LibPkg\nuse CustomMod\nuse LocalHelper\n\
          fn main() : Int\n  Alpha.alpha_val() + LibPkg.lib_val() + CustomMod.custom_val() + LocalHelper.local_val()\nend\n",
    );

    let out = run_stage(
        entry.to_str().unwrap(),
        &LoadOptions::default(),
        CheckStage::Signatures,
    );
    assert!(out.ok(), "manifest app failed: {:?}", out.diags.items());
    let set = out.modules.unwrap();
    assert_eq!(set.manifests.len(), 2);
    assert!(
        set.modules
            .iter()
            .any(|m| m.local_name == "Alpha" && m.name == "DepSrc.Alpha" && m.is_dependency())
    );
    assert!(
        set.modules
            .iter()
            .any(|m| m.local_name == "LeafMod" && m.name == "Leaf.LeafMod" && m.is_dependency())
    );
    assert!(
        set.modules
            .iter()
            .all(|m| !(m.name == "Main" && m.is_dependency()))
    );

    ws.write(
        "dep_acme/src/acme/cookie.mo",
        b"module Acme.Cookie\nexpose external_acme\nfn external_acme() : Int\n  99\nend\n",
    );
    ws.write(
        "pkg_a/mo.toml",
        b"[package]\nname = \"pkg-a\"\nversion = \"0.1.0\"\n",
    );
    ws.write(
        "pkg_a/src/utils.mo",
        b"module Utils\nexpose val, Box(..)\nstruct Box\n  n: Int\nend\nfn val() : Int\n  10\nend\n",
    );
    ws.write(
        "pkg_b/mo.toml",
        b"[package]\nname = \"pkg-b\"\nversion = \"0.1.0\"\n",
    );
    ws.write(
        "pkg_b/src/utils.mo",
        b"module Utils\nexpose val, Wrap(..)\nenum Wrap\n  WrappedOk\nend\nfn val() : Int\n  20\nend\n",
    );
    fs::write(
        &manifest,
        b"[package]\nname = \"override-app\"\n[dependencies]\nacme = { path = \"../dep_acme\" }\nalpha = { path = \"../dep_src\" }\npkg-a = { path = \"../pkg_a\" }\npkg-b = { path = \"../pkg_b\" }\n",
    )
    .unwrap();
    let local_alpha = ws.write(
        "app/cmd/alpha.mo",
        b"module Alpha\nexpose local_alpha\nfn local_alpha() : Int\n  42\nend\n",
    );
    fs::write(
        &entry,
        b"module Main\nuse Alpha\nuse Acme.Cookie\nuse PkgA.Utils as UtilsA\nuse PkgB.Utils as UtilsB\nfn unwrap_box(b: UtilsA.Box) : Int\n  b.n\nend\nfn main() : Int\n  b = UtilsA.Box(n: UtilsA.val())\n  case UtilsB.WrappedOk\n  UtilsB.WrappedOk : Alpha.local_alpha() + Cookie.external_acme() + unwrap_box(b) + UtilsB.val()\n  end\nend\n",
    )
    .unwrap();
    let out = run_stage(
        entry.to_str().unwrap(),
        &LoadOptions::default(),
        CheckStage::Full,
    );
    assert!(
        out.ok(),
        "override + pkg namespace + alias app failed: {:?}",
        out.diags.items()
    );

    fs::write(
        &entry,
        b"module Main\nuse PkgA.Utils as UnusedA{val}\nfn main() : Int\n  val()\nend\n",
    )
    .unwrap();
    let out = run_stage(
        entry.to_str().unwrap(),
        &LoadOptions::default(),
        CheckStage::Full,
    );
    assert!(
        out.diags
            .items()
            .iter()
            .any(|d| d.code == ErrorCode::UnusedImport),
        "expected unused alias E0093, got: {:?}",
        out.diags.items()
    );
    assert_eq!(out.diags.len(), 1, "{:?}", out.diags.items());

    fs::write(
        &manifest,
        b"[package]\nname = \"trans-app\"\n[dependencies]\nalpha = { path = \"../dep_src\" }\n",
    )
    .unwrap();
    fs::write(
        &entry,
        b"module Main\nuse Leaf.LeafMod\nfn main() : Int\n  LeafMod.leaf_val()\nend\n",
    )
    .unwrap();
    let out = run_stage(
        entry.to_str().unwrap(),
        &LoadOptions::default(),
        CheckStage::Load,
    );
    assert!(
        out.diags
            .items()
            .iter()
            .any(|d| d.code == ErrorCode::PackageManifest
                && d.message
                    .as_str_lossy()
                    .contains("does not declare dependency")),
        "expected undeclared transitive E1110, got: {:?}",
        out.diags.items()
    );
    fs::remove_file(&local_alpha).unwrap();

    ws.write(
        "dep_dup1/shared.mo",
        b"module Shared\nexpose v\nfn v() : Int\n  1\nend\n",
    );
    ws.write(
        "dep_dup2/shared.mo",
        b"module Shared\nexpose v\nfn v() : Int\n  2\nend\n",
    );
    fs::write(
        &manifest,
        b"[package]\nname = \"ambig\"\n[dependencies]\nd1 = { path = \"../dep_dup1\" }\nd2 = { path = \"../dep_dup2\" }\n",
    )
    .unwrap();
    fs::write(
        &entry,
        b"module Main\nuse Shared\nfn main() : Int\n  Shared.v()\nend\n",
    )
    .unwrap();
    let out = run_stage(
        entry.to_str().unwrap(),
        &LoadOptions::default(),
        CheckStage::Load,
    );
    assert_eq!(out.diags.len(), 1);
    assert_eq!(out.diags.items()[0].code, ErrorCode::PackageManifest);

    ws.write(
        "cyc_a/mo.toml",
        b"[package]\nname = \"a\"\n[dependencies]\nb = { path = \"../cyc_b\" }\n",
    );
    ws.write(
        "cyc_b/mo.toml",
        b"[package]\nname = \"b\"\n[dependencies]\na = { path = \"../cyc_a\" }\n",
    );
    let cyc_entry = ws.write("cyc_a/main.mo", b"module Main\nfn main()\nend\n");
    let out = run_stage(
        cyc_entry.to_str().unwrap(),
        &LoadOptions::default(),
        CheckStage::Load,
    );
    assert_eq!(out.diags.len(), 1);
    assert_eq!(out.diags.items()[0].code, ErrorCode::PackageManifest);

    let bad_manifests: [&[u8]; 10] = [
        b"[broken\n",
        b"[workspace]\nname = \"x\"\n",
        b"orphan = \"x\"\n",
        b"[package]\nversion = \"0.1.0\"\n",
        b"[package]\nname = \"\"\n",
        b"[package]\nname = \"app\"\n[dependencies]\na = { path = \"../dep_leaf\" }\na = { path = \"../dep_lib\" }\n",
        b"[package]\nname = \"app\"\n[dependencies]\na = { path = \"\" }\n",
        b"[package]\nname = \"app\"\n[dependencies]\na = { path = \"../no_such_dir\" }\n",
        b"[package]\nname = \"app\"\n[dependencies]\na = {}\n",
        b"[package]\nname = \"app\"\0\n",
    ];
    fs::write(&entry, b"module Main\nfn main()\nend\n").unwrap();
    for bad in bad_manifests {
        fs::write(&manifest, bad).unwrap();
        let out = run_stage(
            entry.to_str().unwrap(),
            &LoadOptions::default(),
            CheckStage::Load,
        );
        assert_eq!(out.diags.len(), 1);
        assert_eq!(out.diags.items()[0].code, ErrorCode::PackageManifest);
    }
}

#[test]
fn package_manifest_diagnostics_identify_the_invalid_field_or_selector() {
    let ws = TempDir::new("manifest-diagnostics");
    let entry = ws.write("main.mo", b"module Main\nfn main()\n  Unit\nend\n");
    let entry = entry.to_str().unwrap();
    let options = LoadOptions::default();
    ws.write(
        "mo.toml",
        b"[package]\r\nname = \"demo#1\" # label\r\nversion = \"1.2.3\"\r\n",
    );
    let valid = run_stage(entry, &options, CheckStage::Full);
    assert!(valid.ok(), "{:?}", valid.diags.items());

    let package_cases = [
        ("name = \"other\"", "duplicate package name in mo.toml"),
        ("version = 1", "package fields in mo.toml must be strings"),
        (
            "version = \"1.2.3\" extra",
            "unexpected trailing tokens in mo.toml",
        ),
        (
            "version = \"\"",
            "package version in mo.toml cannot be empty",
        ),
        ("version = \"1.2.3\n", "unterminated string in mo.toml"),
        ("[package]", "duplicate [package] section in mo.toml"),
        (
            "unknown = \"value\"",
            "unknown key under [package] in mo.toml",
        ),
    ];
    let dependency_cases = [
        (
            r#"{ path = "dep", allow = "Clock" }"#,
            "allow in mo.toml must be a list of capability names",
        ),
        (
            r#"{ path = "dep", allow = [], allow = ["Clock"] }"#,
            "duplicate allow key in dependency table",
        ),
        (
            r#"{ path = "dep", allow = ["Int"] }"#,
            "allow in mo.toml names something that is not a capability",
        ),
        (
            r#"{ path = "dep", src = "" }"#,
            "dependency src in mo.toml cannot be empty",
        ),
        (
            r#"{ path = "dep", src = "a", src = "b" }"#,
            "duplicate src key in dependency table",
        ),
        (
            r#"{ path = "dep", }"#,
            "trailing comma in dependency inline table in mo.toml",
        ),
        (
            r#"{ git = "https://example.com/library", version = "v1.2.3" }"#,
            "version in mo.toml must be strict X.Y.Z semantic version",
        ),
        (
            r#"{ git = "https://example.com/library", version = "1.2.3", rev = "v1.2.3" }"#,
            "a dependency table in mo.toml requires path = \"...\", or git = \"...\" with version = \"...\" or rev = \"...\"",
        ),
    ];
    let cases = package_cases
        .map(|(line, message)| (format!("[package]\nname = \"demo\"\n{line}\n"), message))
        .into_iter()
        .chain(dependency_cases.map(|(table, message)| {
            (
                format!("[package]\nname = \"demo\"\n[dependencies]\nexample = {table}\n"),
                message,
            )
        }));
    for (manifest, expected) in cases {
        ws.write("mo.toml", manifest.as_bytes());
        let out = run_stage(entry, &options, CheckStage::Load);
        let diagnostics = out.diags.items();
        assert_eq!(diagnostics.len(), 1, "{manifest}: {diagnostics:?}");
        assert_eq!(
            diagnostics[0].code,
            ErrorCode::PackageManifest,
            "{manifest}"
        );
        assert_eq!(
            diagnostics[0].message.as_str_lossy(),
            expected,
            "{manifest}"
        );
    }
}

#[test]
fn abilities_customizers_cycles_and_depth_limit() {
    assert_eq!(snake_case_name("FooBar"), "foo_bar");
    assert_eq!(snake_case_name("HTTPServer"), "http_server");
    assert_eq!(snake_case_name("FOOBar"), "foo_bar");

    let ws = TempDir::new("abilities");
    let entry = ws.write(
        "main.mo",
        b"module Main\nuse Json{Json}\n\
          struct Custom(T)\n  value: T\nend\n\
          fn to_text(c: Custom(T)) : Text where T: Text\n  \"#{c.value}\"\nend\n\
          fn compare(a: Custom(T), b: Custom(T)) : Ordering where T: Order\n  Equal\nend\n\
          fn to_json(c: Custom(T)) : Json where T: Json\n  Json.Null\nend\n\
          fn from_json(_j: Json) : Result(Custom(T), Text) where T: Json\n  Error(\"x\")\nend\n\
          enum Tree(T)\n  Leaf(T)\n  Branch(left: Tree(T), right: Tree(T))\nend\n\
          enum ClashJson\n  FooBar\n  FOOBar\nend\n\
          actor Worker\n  calls ping\nend\n\
          fn ping() : Int\n  1\nend\n\
          fn use_types(\n\
            _c: Custom(Int),\n\
            _t: Tree(Int),\n\
            _j: ClashJson,\n\
            _w: Worker,\n\
            _f: fn(Int) : Int,\n\
            _m_int: Map(Int, Text),\n\
            _m_txt: Map(Text, Int)\n\
          ) : Unit\n  Unit\nend\n",
    );
    let out = run_stage(
        entry.to_str().unwrap(),
        &LoadOptions::default(),
        CheckStage::Signatures,
    );
    assert!(out.ok(), "setup failed: {:?}", out.diags.items());
    let interfaces = out.interfaces.unwrap();
    let mut sigs = out.signatures.unwrap();

    let json_ty = json_type(&interfaces, &sigs, "Json").unwrap();
    let json_num_ty = json_type(&interfaces, &sigs, "JsonNumber").unwrap();
    let use_sym = SymRef::new(
        ModuleId(0),
        interfaces
            .scope(ModuleId(0))
            .find_symbol_index(b"use_types")
            .unwrap(),
    );
    let (_, use_sig) = sigs.function_signature_by_symbol(use_sym).unwrap();
    let params = sigs.types.get(use_sig.ty.unwrap()).arguments.clone();
    let custom_int = params[0];
    let tree_int = params[1];
    let clash_json = params[2];
    let worker_ty = params[3];
    let fn_ty = params[4];
    let map_int_txt = params[5];
    let map_txt_int = params[6];

    let mut ctx = AbilityContext::new(&interfaces, &mut sigs);

    let p_text = ctx.prove_ability(custom_int, SourceAbility::Text).unwrap();
    assert_eq!(
        ctx.arena.get(p_text).kind,
        AbilityImplementationKind::Function
    );
    assert!(ctx.arena.get(p_text).function.is_some());
    assert_eq!(ctx.arena.get(p_text).parts.len(), 1);

    let p_order = ctx.prove_ability(custom_int, SourceAbility::Order).unwrap();
    assert_eq!(
        ctx.arena.get(p_order).kind,
        AbilityImplementationKind::Function
    );

    let p_json = ctx.prove_ability(custom_int, SourceAbility::Json).unwrap();
    assert_eq!(
        ctx.arena.get(p_json).kind,
        AbilityImplementationKind::Function
    );
    assert!(ctx.arena.get(p_json).encode_function.is_some());
    assert!(ctx.arena.get(p_json).decode_function.is_some());

    for ab in [
        SourceAbility::Equal,
        SourceAbility::Hash,
        SourceAbility::Order,
        SourceAbility::Text,
        SourceAbility::Json,
    ] {
        let p = ctx.prove_ability(tree_int, ab).unwrap();
        assert_eq!(ctx.arena.get(p).kind, AbilityImplementationKind::Derived);
    }

    let p_j = ctx.prove_ability(json_ty, SourceAbility::Json).unwrap();
    assert_eq!(ctx.arena.get(p_j).kind, AbilityImplementationKind::Native);
    let p_jn = ctx.prove_ability(json_num_ty, SourceAbility::Json).unwrap();
    assert_eq!(ctx.arena.get(p_jn).kind, AbilityImplementationKind::Native);

    assert!(
        ctx.prove_ability(clash_json, SourceAbility::Equal)
            .is_some()
    );
    assert!(ctx.prove_ability(clash_json, SourceAbility::Json).is_none());
    assert_eq!(ctx.error.as_ref().unwrap().code, ErrorCode::AbilityMissing);
    ctx.reset_cache();

    assert!(
        ctx.prove_ability(map_txt_int, SourceAbility::Json)
            .is_some()
    );
    assert!(
        ctx.prove_ability(map_int_txt, SourceAbility::Json)
            .is_none()
    );
    assert_eq!(ctx.error.as_ref().unwrap().code, ErrorCode::AbilityMissing);
    ctx.reset_cache();

    for denied_ty in [worker_ty, fn_ty] {
        assert!(ctx.prove_ability(denied_ty, SourceAbility::Equal).is_none());
        assert_eq!(ctx.error.as_ref().unwrap().code, ErrorCode::AbilityMissing);
        ctx.reset_cache();
    }
    for cap in CAPABILITY_NAMES {
        let cap_ty = ctx.signatures.types.intern_builtin(cap);
        if matches!(cap, "ProcessId" | "MonitorRef") {
            assert!(ctx.prove_ability(cap_ty, SourceAbility::Equal).is_some());
            assert!(ctx.prove_ability(cap_ty, SourceAbility::Hash).is_some());
            assert_eq!(
                ctx.prove_ability(cap_ty, SourceAbility::Text).is_some(),
                cap == "ProcessId"
            );
            ctx.reset_cache();
            continue;
        }
        assert!(ctx.prove_ability(cap_ty, SourceAbility::Equal).is_none());
        assert_eq!(ctx.error.as_ref().unwrap().code, ErrorCode::AbilityMissing);
        ctx.reset_cache();
    }

    let sqlite_val = ctx.signatures.types.intern_builtin("Sqlite.Value");
    let bytes_ty = ctx.signatures.types.intern_builtin("Bytes");
    assert!(ctx.prove_ability(sqlite_val, SourceAbility::Text).is_some());
    assert!(ctx.prove_ability(bytes_ty, SourceAbility::Text).is_none());
    assert_eq!(ctx.error.as_ref().unwrap().code, ErrorCode::AbilityMissing);
    ctx.reset_cache();

    let mut deep_src = String::from("module Main\n");
    for i in 0..2048 {
        if i + 1 < 2048 {
            deep_src.push_str(&format!("struct R{i}\n  next: Option(R{})\nend\n", i + 1));
        } else {
            deep_src.push_str(&format!("struct R{i}\n  next: Option(Int)\nend\n"));
        }
    }
    deep_src.push_str("fn keys(_x: Set(Option(R0))) : Unit\n  Unit\nend\n");
    let deep_entry = ws.write("deep/main.mo", deep_src.as_bytes());
    let deep_out = run_stage(
        deep_entry.to_str().unwrap(),
        &no_lib_options(),
        CheckStage::Signatures,
    );
    assert!(!deep_out.ok());
    assert_eq!(deep_out.diags.items()[0].code, ErrorCode::CheckAbilityDepth);
}

#[test]
fn nonregular_mutual_data_recursion_and_service_expr_type_resolvers() {
    let ws = TempDir::new("recursion");
    let mut_entry = ws.write(
        "mutual/main.mo",
        b"module Main\nstruct A(T)\n  b: B(List(T))\nend\nstruct B(U)\n  a: A(U)\nend\n",
    );
    let out = run_stage(
        mut_entry.to_str().unwrap(),
        &no_lib_options(),
        CheckStage::Signatures,
    );
    assert!(!out.ok());
    assert_eq!(out.diags.items()[0].code, ErrorCode::DataRecursion);
    assert!(
        out.diags.items()[0]
            .message
            .as_str_lossy()
            .contains("A holds B")
    );

    let api_entry = ws.write(
        "implicit/main.mo",
        b"module Main\n\
          fn helper(_db: Sqlite.Database, _r: Sqlite.Rows, _v: Sqlite.Value, _f: Files.File) : Unit\n\
            Unit\n\
          end\n\
          fn main()\n\
          end\n",
    );
    let api_out = run_stage(
        api_entry.to_str().unwrap(),
        &LoadOptions::default(),
        CheckStage::Signatures,
    );
    assert!(
        api_out.ok(),
        "implicit Sqlite failed: {:?}",
        api_out.diags.items()
    );
    let set = api_out.modules.unwrap();
    assert!(set.modules.iter().any(|m| m.name == "Sqlite"));
    assert!(set.modules.iter().any(|m| m.name == "Json"));
    assert!(set.modules.iter().any(|m| m.name == "Date"));

    let svc_entry = ws.write(
        "svc/main.mo",
        b"module Main\nstruct State\n  n: Int\nend\n\
          durable actor Counter\n  state State = State(n: 0)\n  calls inc\nend\n\
          fn inc(s: State, _now: Time) : Int\n  s.n\nend\n\
          fn id(x: T) : T\n  x\nend\n",
    );
    let svc_out = run_stage(
        svc_entry.to_str().unwrap(),
        &no_lib_options(),
        CheckStage::Signatures,
    );
    assert!(svc_out.ok());
    let svc_set = svc_out.modules.unwrap();
    let svc_ifaces = svc_out.interfaces.unwrap();
    let mut svc_sigs = svc_out.signatures.unwrap();
    let tree = &svc_set.modules[0].syntax.tree;
    let items_nid = tree.node(svc_set.modules[0].syntax.root).children[1].unwrap();
    let svc_nid = tree.node(items_nid).children[1].unwrap();
    let svc_clauses = tree.node(svc_nid).children[1].unwrap();
    let state_clause = tree.node(svc_clauses).children[0].unwrap();
    let mut d = DiagBag::new();
    let state_ty = resolve_service_type(
        &svc_set,
        &svc_ifaces,
        &mut svc_sigs,
        ModuleId(0),
        state_clause,
        &mut d,
    )
    .unwrap();
    assert_eq!(svc_sigs.types.get(state_ty).name, "State");
    assert!(!d.has_any());

    let fn_sym = SymRef::new(
        ModuleId(0),
        svc_ifaces
            .scope(ModuleId(0))
            .find_symbol_index(b"id")
            .unwrap(),
    );
    let (fn_id, _) = svc_sigs.function_signature_by_symbol(fn_sym).unwrap();
    let fn_decl = tree.node(svc_ifaces.symbol(fn_sym).declaration);
    let ret_ann = fn_decl.children[2].unwrap();
    let expr_ty =
        resolve_expression_type(&svc_set, &svc_ifaces, &mut svc_sigs, fn_id, ret_ann, &mut d)
            .unwrap();
    assert_eq!(svc_sigs.types.get(expr_ty).kind, SourceTypeKind::Parameter);
    assert_eq!(svc_sigs.types.get(expr_ty).name, "T");
    assert!(!d.has_any());
    assert!(check_data_recursion(&svc_ifaces, &mut svc_sigs, &mut d));
}

#[test]
fn source_size_and_path_limits() {
    let ws = TempDir::new("limits");
    let mut big = vec![b' '; (MO_LIMIT_FILE_SIZE as usize) + 1];
    for i in (4095..(MO_LIMIT_FILE_SIZE as usize)).step_by(4096) {
        big[i] = b'\n';
    }
    big[..10].copy_from_slice(b"module M0\n");
    let entry = ws.write("m0.mo", &big);
    let out = run_stage(entry.to_str().unwrap(), &no_lib_options(), CheckStage::Load);
    assert_eq!(out.diags.len(), 1);
    assert_eq!(out.diags.items()[0].code, ErrorCode::FileTooBig);

    let long_path = "x".repeat((MO_LIMIT_PATH_SIZE as usize) + 1);
    let out = run_stage(&long_path, &no_lib_options(), CheckStage::Load);
    assert_eq!(out.diags.len(), 1);
    assert_eq!(out.diags.items()[0].code, ErrorCode::PathTooLong);

    let mut main_src = String::from("module Main\n");
    for i in 0..9 {
        main_src.push_str(&format!("use M{i}\n"));
    }
    let prog_entry = ws.write("prog/main.mo", main_src.as_bytes());
    let mut chunk = vec![b' '; MO_LIMIT_FILE_SIZE as usize];
    for i in (4095..(MO_LIMIT_FILE_SIZE as usize)).step_by(4096) {
        chunk[i] = b'\n';
    }
    for i in 0..9 {
        let hdr = format!("module M{i}\n");
        chunk[..hdr.len()].copy_from_slice(hdr.as_bytes());
        ws.write(&format!("prog/m{i}.mo"), &chunk);
        chunk[..hdr.len()].fill(b' ');
    }
    let out = run_stage(
        prog_entry.to_str().unwrap(),
        &no_lib_options(),
        CheckStage::Load,
    );
    assert_eq!(out.diags.len(), 1);
    assert_eq!(out.diags.items()[0].code, ErrorCode::ProgramTooBig);
    assert_eq!(MO_LIMIT_PROGRAM_SIZE, 64 << 20);
    assert_eq!(MO_LIMIT_FILES, 4096);
    assert_eq!(MO_LIMIT_MODULE_IMPORTS, 1 << 20);
}

#[test]
fn deterministic_fuzz_smoke_loader_modules_signatures_abilities() {
    let mut seed = 0x5EED_2C01_u64;
    let mut next_u64 = || -> u64 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    let type_atoms = [
        "Int",
        "Float",
        "Text",
        "Bool",
        "Bytes",
        "Range",
        "Console",
        "T",
        "U",
        "A",
        "Box(Int)",
        "Box(T)",
        "List(T)",
        "Map(T, Int)",
        "Set(Float)",
        "Set(T)",
        "Option(A)",
        "Result(T, Text)",
        "Unknown",
        "fn(Int) : Bool",
        "(Int, T)",
        "Missing(Int, Int)",
    ];
    let abilities = ["Equal", "Hash", "Order", "Text", "Number", "Json", "Bogus"];
    let fn_names = [
        "work",
        "ready?",
        "to_text",
        "compare",
        "to_json",
        "from_json",
        "dup",
    ];

    for round in 0..200 {
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();

        let mut mod_a = String::from("module A\n");
        if next_u64() % 2 == 0 {
            mod_a.push_str("expose Box(..), Choice(..), work\n");
        } else {
            mod_a.push_str("expose Box, Choice\n");
        }
        if next_u64() % 5 == 0 {
            mod_a.push_str("use Main\n");
        }
        let field_ty = type_atoms[(next_u64() as usize) % type_atoms.len()];
        mod_a.push_str(&format!(
            "struct Box(T)\n  item: {field_ty}\nend\nenum Choice\n  One\n  Two\nend\n\
             fn work(x: Int) : Int\n  x\nend\n"
        ));

        let mut main_src = String::from("module Main\n");
        match next_u64() % 4 {
            0 => main_src.push_str("use A\n"),
            1 => main_src.push_str("use A{Box, Choice}\n"),
            2 => main_src.push_str("use A{One}\n"),
            _ => main_src.push_str("use A{Box, Box}\n"),
        }
        let p_ty = type_atoms[(next_u64() as usize) % type_atoms.len()];
        let r_ty = type_atoms[(next_u64() as usize) % type_atoms.len()];
        let f_name = fn_names[(next_u64() as usize) % fn_names.len()];
        let ab = abilities[(next_u64() as usize) % abilities.len()];
        let where_clause = if next_u64() % 2 == 0 {
            format!(" where T: {ab}")
        } else {
            String::new()
        };
        main_src.push_str(&format!(
            "struct Local(T)\n  x: {p_ty}\nend\n\
             fn {f_name}(a: {p_ty}) : {r_ty}{where_clause}\n  stop \"x\"\nend\n"
        ));
        if round % 7 == 0 {
            main_src.push_str("struct Cycle(T)\n  next: Cycle(List(T))\nend\n");
        }

        sources.add_bytes("main.mo", main_src.as_bytes()).unwrap();
        sources.add_bytes("a.mo", mod_a.as_bytes()).unwrap();
        if let Some(set) = load_program_sources(&mut sources, None, &mut diags) {
            let _ = check_program(Some(&sources), set, &mut diags);
        }
    }
}

fn check_inline_program(
    source: &str,
    with_library: bool,
) -> (Option<crate::CheckedProgram>, DiagBag) {
    let ws = TempDir::new("inline");
    let entry = ws.write("main.mo", source.as_bytes());
    let options = if with_library {
        LoadOptions::default()
    } else {
        no_lib_options()
    };
    let out = run_stage(entry.to_str().unwrap(), &options, CheckStage::Full);
    (out.program, out.diags)
}

#[test]
fn body_inference_literals_map_keys_and_nesting_depth() {
    let bin_ok = format!("0b{}{}", "1".repeat(53), "0".repeat(971));
    let bin_over = format!("0b{}1{}", "1".repeat(53), "0".repeat(970));
    let hex_over = format!("0x{}", "f".repeat(257));
    let dec_over = "179769313486231580793728971405303415079934132710037826936173778980444968292764750946649\
                    017977587207096330286416692887910946555547851940402630657488671505820681908902000708383\
                    676273854845817711531764475730270069855571366959622842914819860834936475292719074168444\
                    365510704342711559699508093042880177904174497792";
    let dec_ok = format!("{}1", &dec_over[..dec_over.len() - 1]);
    let cases: &[(&str, &str, bool)] = &[
        ("Int", "9223372036854775807", true),
        ("Int", "-9223372036854775808", true),
        ("Int", "-9223372036854775809", false),
        ("Byte", "255", true),
        ("Byte", "256", false),
        ("Decimal", "170141183460469231731.687303715884105727", true),
        ("Decimal", "170141183460469231731.687303715884105728", false),
        ("Decimal", "0.000000000000000001", true),
        ("Decimal", "0.0000000000000000001", false),
        ("Float", &bin_ok, true),
        ("Float", &bin_over, false),
        ("Float", &hex_over, false),
        ("BigInt", &hex_over, true),
        ("Float", dec_over, false),
        ("Float", &dec_ok, true),
    ];
    for &(ty, lit, valid) in cases {
        let src = format!("module Main\nfn run() : {ty}\n  {lit}\nend\nfn main()\nend\n");
        let (prog, diags) = check_inline_program(&src, false);
        assert_eq!(prog.is_some(), valid, "literal {lit} as {ty}");
        if !valid {
            assert_eq!(diags.items()[0].code, ErrorCode::LiteralRange);
        }
    }

    let (prog, diags) = check_inline_program(
        "module Main\nfn f(x: T) : T where T: Number\n  x + 9223372036854775808\nend\nfn main() : Int\n  f(1)\nend\n",
        false,
    );
    assert!(prog.is_none());
    assert_eq!(diags.items()[0].code, ErrorCode::LiteralRange);

    for (ty, keys, dup) in [
        ("Int", "1: 3, 0x1: 5", true),
        ("Int", "-0: 3, 0: 5", true),
        ("Decimal", "1: 3, 1.00: 5", true),
        ("Decimal", "1.1: 3, 11: 5", false),
        ("Text", "\"a\": 3, \"\\u{61}\": 5", true),
        ("Text", "\"a\\u{0}b\": 3, \"a\\u{0}c\": 5", false),
    ] {
        let src =
            format!("module Main\nfn run() : Map({ty}, Int)\n  {{{keys}}}\nend\nfn main()\nend\n");
        let (prog, diags) = check_inline_program(&src, false);
        assert_eq!(prog.is_none(), dup, "map keys {keys} ({ty})");
        if dup {
            assert_eq!(diags.items()[0].code, ErrorCode::MapKeyRepeated);
        }
    }

    let depth = (mo_def::limits::MO_LIMIT_NESTING_DEPTH as usize) - 1;
    let mut deep = String::from(
        "module Main\nfn run(a: Bool, b: Bool, c: Bool, d: Range, e: Int, f: Int, g: Int, h: fn(Bool) : Int) : Bool\n",
    );
    for _ in 0..depth {
        deep.push_str("a implies b or c and not d == e .. f + g * -h(");
    }
    deep.push('a');
    for _ in 0..depth {
        deep.push(')');
    }
    deep.push_str("\nend\nfn main()\nend\n");
    std::thread::Builder::new()
        .stack_size(mo_def::limits::MO_SOURCE_STACK_SIZE as usize)
        .spawn(move || {
            let (prog, diags) = check_inline_program(&deep, false);
            assert!(
                prog.is_some() && !diags.has_any(),
                "deep expr failed: {:?}",
                diags.items()
            );
        })
        .unwrap()
        .join()
        .unwrap();

    let (prog, diags) = check_inline_program(
        "module Main\nfn run(r: Result(Int, Text)) : Int\n  r or 0\nend\nfn main()\nend\n",
        false,
    );
    assert!(prog.is_none());
    assert_eq!(diags.items()[0].code, ErrorCode::ConditionType);
    assert!(
        diags.items()[0]
            .message
            .as_str_lossy()
            .contains("not Result")
    );
}

#[test]
fn maranget_pattern_exhaustiveness_byte_domain_and_work_budget() {
    for count in [255u32, 256u32] {
        let mut src = String::from("module Main\nfn run(value: Byte) : Int\n  case value\n");
        for i in 0..count {
            if i == 255 {
                src.push_str("    0xff: 0\n");
            } else {
                src.push_str(&format!("    {i}: 0\n"));
            }
        }
        src.push_str("  end\nend\nfn main()\nend\n");
        let (prog, diags) = check_inline_program(&src, false);
        assert_eq!(prog.is_some(), count == 256);
        if count == 255 {
            assert_eq!(diags.items()[0].code, ErrorCode::CaseIncomplete);
            assert!(
                diags.items()[0]
                    .message
                    .as_str_lossy()
                    .contains("missing: 255")
            );
        }
    }

    let mut diag_src = String::from("module Main\nfn run(value: (Bool");
    for _ in 1..20 {
        diag_src.push_str(", Bool");
    }
    diag_src.push_str(")) : Int\n  case value\n");
    for i in 0..40 {
        diag_src.push_str("    (");
        for j in 0..20 {
            if j != 0 {
                diag_src.push_str(", ");
            }
            if i / 2 != j {
                diag_src.push('_');
            } else if i % 2 == 0 {
                diag_src.push_str("true");
            } else {
                diag_src.push_str("false");
            }
        }
        diag_src.push_str("): 0\n");
    }
    diag_src.push_str("  end\nend\nfn main()\nend\n");
    let (prog, diags) = check_inline_program(&diag_src, false);
    assert!(prog.is_none());
    assert_eq!(diags.items()[0].code, ErrorCode::CheckWork);

    let (prog, diags) = check_inline_program(
        "module Main\nfn run(opt: Option(Int)) : Int\n  case opt\n    _: 0\n  end\nend\nfn main()\nend\n",
        false,
    );
    assert!(prog.is_none());
    assert_eq!(diags.items()[0].code, ErrorCode::CaseCatchAll);

    let broken = "module Main\nenum Reply\n  Yes(value: Int)\n  No\nend\n\
                  fn run(reply: Reply) : Int\n  case reply\n    Yes(n): n\n    No: 0\n  end\nend\nfn main()\nend\n";
    let (prog, diags) = check_inline_program(broken, false);
    assert!(prog.is_none());
    assert_eq!(diags.items()[0].code, ErrorCode::PatternFields);
    assert_eq!(diags.items()[0].fixes.len(), 1);
    let edit = &diags.items()[0].fixes[0].edits[0];
    let fixed = format!(
        "{}{}{}",
        &broken[..edit.span.start as usize],
        edit.replacement.as_str_lossy(),
        &broken[edit.span.end as usize..]
    );
    let (prog2, diags2) = check_inline_program(&fixed, false);
    assert!(prog2.is_some() && !diags2.has_any());
}

#[test]
fn captures_polymorphic_recursion_and_constant_dag_ordering() {
    let (prog, diags) = check_inline_program(
        "module Main\nfn main()\n  var x = 0\n  f = fn()\n    x = 1\n  end\n  f()\n  assert x == 1\nend\n",
        false,
    );
    assert!(prog.is_none());
    assert_eq!(diags.items()[0].code, ErrorCode::LambdaWrite);

    let (prog, diags) = check_inline_program(
        "module Main\nfn store(x: T) : List(T)\n  [x]\nend\n\
         fn main(console: Console)\n  _fs = store(fn() console.print(\"a\") end)\nend\n",
        false,
    );
    assert!(prog.is_none());
    assert_eq!(diags.items()[0].code, ErrorCode::CapabilityCapture);

    let (prog, diags) = check_inline_program(
        "module Main\nfn a(x: T) : Int\n  b([x])\nend\nfn b(y: U) : Int\n  a(y)\nend\nfn main()\nend\n",
        false,
    );
    assert!(prog.is_none());
    assert_eq!(diags.items()[0].code, ErrorCode::PolymorphicRecursion);

    let mut chain = String::from("module Main\n");
    for i in 0..5000 {
        if i + 1 < 5000 {
            chain.push_str(&format!("c{i} = c{}\n", i + 1));
        } else {
            chain.push_str(&format!("c{i} = 13\n"));
        }
    }
    chain.push_str("fn main() : Int\n  c0\nend\n");
    let (prog, diags) = check_inline_program(&chain, false);
    assert!(prog.is_some() && !diags.has_any());
    let prog = prog.unwrap();
    assert_eq!(prog.constants.len(), 5000);
    assert_eq!(
        prog.interfaces.symbol(prog.constants[0].symbol).name,
        "c4999"
    );
    assert_eq!(
        prog.interfaces.symbol(prog.constants[4999].symbol).name,
        "c0"
    );
    assert_eq!(prog.entry.result, CheckedEntryResult::Status);

    let (prog, diags) = check_inline_program(
        "module Main\nvalue = [1].map(reader).size\nfn reader(_n: Int) : Int\n  value\nend\nfn main()\nend\n",
        true,
    );
    assert!(prog.is_none());
    assert_eq!(diags.items()[0].code, ErrorCode::ConstantCycle);

    let (prog, diags) = check_inline_program("module Main\nready? = 17\nfn main()\nend\n", false);
    assert!(prog.is_none());
    assert_eq!(diags.items()[0].code, ErrorCode::BoolName);
}

#[test]
fn services_fixes_promises_queries_migrations_and_apis() {
    let svc_src = "module Main\n\
                   struct State\n  value: Int\nend\n\
                   struct OldState\n  value: Int\nend\n\
                   durable actor Counter\n\
                     state State = State(value: 0)\n\
                     calls read, bump, maybe_bump\n\
                     every 2.minutes tick\n\
                     promise \"bump adds n\" on bump\n\
                       after.value == before.value + n\n\
                       allows before: State(value: 1), after: State(value: 4), now: Time.parse(\"2026-01-01T00:00:00Z\") or stop \"t\", n: 3, reply: 1\n\
                       forbids before: State(value: 1), after: State(value: 2), now: Time.parse(\"2026-01-01T00:00:00Z\") or stop \"t\", n: 3, reply: 1\n\
                     end\n\
                   end\n\
                   fn read(state: State, _now: Time) : Int\n  state.value\nend\n\
                   fn bump(state: State, _now: Time, n: Int) : (State, Int)\n  (State(value: state.value + n), state.value)\nend\n\
                   fn maybe_bump(state: State, _now: Time) : Result((State, Bool), Text)\n  Ok((state, true))\nend\n\
                   fn tick(state: State, _now: Time) : State\n  state\nend\n\
                   fn inspect(state: State) : Int\n  state.value\nend\n\
                   fn migrate(old: OldState) : State\n  State(value: old.value)\nend\n";
    let (prog, diags) = check_inline_program(svc_src, false);
    assert!(
        prog.is_some() && !diags.has_any(),
        "durable actor failed: {:?}",
        diags.items()
    );
    let mut prog = prog.unwrap();
    assert_eq!(prog.services.len(), 1);
    assert!(prog.services[0].is_durable);
    assert_eq!(prog.services[0].tools.len(), 3);
    assert_eq!(prog.services[0].tools[0].reply, ServiceReply::ReadOnly);
    assert_eq!(prog.services[0].tools[1].reply, ServiceReply::Update);
    assert_eq!(prog.services[0].tools[2].reply, ServiceReply::ResultUpdate);
    assert_eq!(prog.services[0].timers.len(), 1);
    assert_eq!(prog.services[0].promises.len(), 1);
    assert_eq!(
        prog.services[0].promises[0].spec.kind,
        CheckedSpecKind::Promise
    );
    assert_eq!(prog.services[0].promises[0].tool, Some(1));
    assert_eq!(prog.services[0].promises[0].anchors.len(), 2);

    let mut qdiags = DiagBag::new();
    let qres = check_query_entry(&mut prog, b"inspect", QueryInput::State, None, &mut qdiags);
    assert!(matches!(qres, QueryEntryStatus::Accepted(_)) && !qdiags.has_any());

    let old_sym = SymRef::new(
        ModuleId(0),
        prog.interfaces
            .scope(ModuleId(0))
            .find_symbol_index(b"OldState")
            .unwrap(),
    );
    let old_ty = prog
        .signatures
        .nominals
        .iter()
        .find(|n| prog.signatures.types.get(n.ty).owner.as_source() == Some(old_sym))
        .unwrap()
        .ty;
    let mut mdiags = DiagBag::new();
    let mres = check_migration_entry(&mut prog, b"migrate", old_ty, &mut mdiags);
    assert!(matches!(mres, QueryEntryStatus::Accepted(_)) && !mdiags.has_any());

    let readonly_state = "module Main\n\
                          struct Snap\n  count: Int\nend\n\
                          enum ReadErr\n  Locked\nend\n\
                          durable actor Counter\n  state Snap = Snap(count: 0)\n  calls current, try_current, inc\nend\n\
                          fn current(state: Snap, _now: Time) : Snap\n  state\nend\n\
                          fn try_current(state: Snap, _now: Time) : Result(Snap, ReadErr)\n  Ok(state)\nend\n\
                          fn inc(state: Snap, _now: Time) : (Snap, Int)\n  next = Snap(count: state.count + 1)\n  (next, next.count)\nend\n";
    let (prog, diags) = check_inline_program(readonly_state, false);
    assert!(
        prog.is_some() && !diags.has_any(),
        "read-only actor calls returning State or Result(State, E) must be accepted: {:?}",
        diags.items()
    );
    let prog = prog.unwrap();
    assert_eq!(prog.services[0].tools[0].reply, ServiceReply::ReadOnly);
    assert_eq!(prog.services[0].tools[1].reply, ServiceReply::ReadOnly);
    assert_eq!(prog.services[0].tools[2].reply, ServiceReply::Update);

    let int_state = "module Main\n\
                     durable actor IntCounter\n  state Int = 0\n  calls get\nend\n\
                     fn get(state: Int, _now: Time) : Int\n  state\nend\n";
    let (prog, diags) = check_inline_program(int_state, false);
    assert!(
        prog.is_some() && !diags.has_any(),
        "read-only actor call returning Int state must be accepted: {:?}",
        diags.items()
    );
    assert_eq!(
        prog.unwrap().services[0].tools[0].reply,
        ServiceReply::ReadOnly
    );

    let actor_src = "module Main\n\
                     struct CounterState\n  total: Int\nend\n\
                     durable actor Counter\n  state CounterState = CounterState(total: 0)\n  calls inc, current\nend\n\
                     ## Increment counter.\n\
                     fn inc(s: CounterState, _t: Time, d: Int) : (CounterState, Int)\n  (CounterState(total: s.total + d), s.total + d)\nend\n\
                     ## Read current value.\n\
                     fn current(s: CounterState, _t: Time) : Int\n  s.total\nend\n\
                     fn main(io: Console, ctr: Counter)\n  _v = ctr.inc(5)\n  io.print(\"#{ctr.current}\")\nend\n\
                     test \"actor test\"\n\
                       c = Actor.start(Counter)\n\
                       assert c.inc(3) == 3\n\
                       st = Actor.state(c)\n\
                       assert st == Ok(CounterState(total: 3))\n\
                     end\n";
    let (prog, diags) = check_inline_program(actor_src, true);
    assert!(
        prog.is_some() && !diags.has_any(),
        "actor failed: {:?}",
        diags.items()
    );
    let prog = prog.unwrap();
    assert_eq!(prog.services.len(), 1);
    assert!(prog.services[0].is_durable);
    assert_eq!(prog.entry.capabilities.len(), 2);

    let eph_src = "module Main\nstruct EState\n  v: Int\nend\nactor E\n  state EState = EState(v: 0)\n  calls peek\nend\nfn peek(s: EState, _t: Time) : Int\n  s.v\nend\nfn inspect(s: EState) : Int\n  s.v\nend\nfn main()\nend\n";
    let (mut eprog, ediags) = check_inline_program(eph_src, false);
    assert!(!ediags.has_any(), "{:?}", ediags.items());
    let mut qd2 = DiagBag::new();
    let q2 = check_query_entry(
        eprog.as_mut().unwrap(),
        b"inspect",
        QueryInput::State,
        None,
        &mut qd2,
    );
    assert!(matches!(q2, QueryEntryStatus::Refused));
    assert_eq!(qd2.items()[0].code, ErrorCode::QueryState);

    let state_bad = "module Main\nstruct CState\n  v: Int\nend\nactor C\n  state CState = CState(v: 0)\n  calls peek\nend\nfn peek(s: CState, _t: Time) : Int\n  s.v\nend\nfn main()\n  c = Actor.start(C)\n  _ = Actor.state(c)\nend\n";
    let (p_bad, d_bad) = check_inline_program(state_bad, false);
    assert!(p_bad.is_none());
    assert_eq!(d_bad.items()[0].code, ErrorCode::FakeOutsideSpec);

    let sim_bad = "module Main\nfn main()\nend\ntest \"old sim\"\n  _ = Simulation.start(Main, Time.parse(\"2026-01-01T00:00:00Z\") or stop \"t\")\nend\n";
    let (p_sim, d_sim) = check_inline_program(sim_bad, true);
    assert!(p_sim.is_none());
    assert_eq!(d_sim.items()[0].code, ErrorCode::ImportMissing);
}

#[test]
fn check_internal_limit_error_codes_exercised() {
    use mo_def::limits::MO_LIMIT_PROGRAM_CHECK_WORK;

    let lib_dir = std::env::temp_dir().join(format!("mo-check-lib-limit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&lib_dir);
    std::fs::create_dir_all(&lib_dir).unwrap();
    for i in 0..4 {
        std::fs::write(lib_dir.join(format!("f{i}.txt")), b"").unwrap();
    }
    let mut sources = SourceMap::new();
    sources
        .add_bytes(
            b"main.mo".to_vec(),
            b"module Main\nfn main()\nend\n".to_vec(),
        )
        .unwrap();
    let opts = LoadOptions {
        library: LibraryMode::Directory(lib_dir.clone()),
        ..LoadOptions::default()
    };
    let mut diags = DiagBag::new();
    assert!(
        crate::load::load_bundle_with_library_entry_limit(&mut sources, &opts, 3, &mut diags)
            .is_none()
    );
    assert!(
        diags
            .items()
            .iter()
            .any(|d| d.code == ErrorCode::LibraryTooBig),
        "expected E1059 LibraryTooBig, got {:?}",
        diags.items()
    );
    let _ = std::fs::remove_dir_all(&lib_dir);

    let mut sources = SourceMap::new();
    sources
        .add_bytes(
            b"main.mo".to_vec(),
            b"module Main\nuse A\nuse B\nfn main() : Int\n  A.fa() + B.fb()\nend\n".to_vec(),
        )
        .unwrap();
    sources
        .add_bytes(
            b"a.mo".to_vec(),
            b"module A\nexpose fa\nuse Lib{x1, x2, x3}\nfn fa() : Int\n  x1 + x2 + x3\nend\n"
                .to_vec(),
        )
        .unwrap();
    sources
        .add_bytes(
            b"b.mo".to_vec(),
            b"module B\nexpose fb\nuse Lib{x1, x2, x3}\nfn fb() : Int\n  x1 + x2 + x3\nend\n"
                .to_vec(),
        )
        .unwrap();
    sources
        .add_bytes(
            b"lib.mo".to_vec(),
            b"module Lib\nexpose x1, x2, x3\nx1 = 1\nx2 = 2\nx3 = 3\n".to_vec(),
        )
        .unwrap();
    let mut load_diags = DiagBag::new();
    let no_lib = LoadOptions {
        library: LibraryMode::None,
        ..LoadOptions::default()
    };
    let set = crate::load_bundle_with_library(&mut sources, &no_lib, &mut load_diags)
        .unwrap_or_else(|| unreachable!("load 4-module bundle failed: {:?}", load_diags.items()));

    let mut d_mod = DiagBag::new();
    assert!(crate::modules::resolve_modules_with_limits(&set, 2, 100, &mut d_mod).is_none());
    assert!(
        d_mod
            .items()
            .iter()
            .any(|d| d.code == ErrorCode::TooManyImports),
        "expected E1060 TooManyImports, got {:?}",
        d_mod.items()
    );

    let mut d_prog = DiagBag::new();
    assert!(crate::modules::resolve_modules_with_limits(&set, 10, 4, &mut d_prog).is_none());
    assert!(
        d_prog
            .items()
            .iter()
            .any(|d| d.code == ErrorCode::TooManyProgramImports),
        "expected E1100 TooManyProgramImports, got {:?}",
        d_prog.items()
    );

    let mut full_diags = DiagBag::new();
    let interfaces = resolve_modules(&set, &mut full_diags).expect("resolve modules");
    let mut signatures = crate::prepare_available_signatures(&set, &interfaces, &mut full_diags)
        .expect("prepare signatures");
    assert!(!signatures.imports.is_empty());
    signatures.work = MO_LIMIT_PROGRAM_CHECK_WORK;
    let mut work_diags = DiagBag::new();
    assert!(!crate::program::check_imports(
        &set,
        &mut signatures,
        &mut work_diags
    ));
    assert!(
        work_diags
            .items()
            .iter()
            .any(|d| d.code == ErrorCode::CheckProgramWork),
        "expected E1107 CheckProgramWork, got {:?}",
        work_diags.items()
    );
}

#[test]
fn cross_module_named_pattern_defaults_do_not_overflow_caller_syntax_tree() {
    use std::fmt::Write as _;

    let mut lib_src = String::from("module Lib\nexpose Action(..)\n\n");
    for i in 0..80 {
        let _ = writeln!(lib_src, "fn helper_{i}(x: Int) : Int\n  x + {i}\nend\n");
    }
    lib_src.push_str(
        "enum Action(S)\n  Keep(state: S)\n  Update(state: S)\n  Label(title: Text, state: S)\nend\n",
    );

    let main_src = "module Main\nuse Lib\n\n\
        fn pick(act: Lib.Action(Int)) : Int\n\
          case act\n\
            Lib.Update(state: n): n\n\
            Lib.Keep(state: _) | Lib.Label(title: _, state: _): 0\n\
          end\n\
        end\n\n\
        fn main() : Int\n\
          pick(Lib.Update(state: 7))\n\
        end\n";

    let mut sources = SourceMap::new();
    sources
        .add_bytes("lib.mo", lib_src.as_bytes())
        .expect("add lib.mo");
    sources
        .add_bytes("main.mo", main_src.as_bytes())
        .expect("add main.mo");
    let mut diags = DiagBag::new();
    let set =
        load_program_sources(&mut sources, None, &mut diags).expect("load multi-module program");
    assert!(
        check_program(Some(&sources), set, &mut diags).is_some(),
        "unexpected diagnostics: {:?}",
        diags.items()
    );
}

#[test]
fn slice_1_4_generics_else_user_ability_and_scoped_captures() {
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let opts = LoadOptions {
        library: LibraryMode::default_embedded(),
        ..LoadOptions::default()
    };
    let path_str = repo_root()
        .join("tests/golden/cap-closure-scoped/main.mo")
        .to_string_lossy()
        .into_owned();
    let set = load_program(&mut sources, &path_str, &opts, &mut diags).expect("load");
    let checked = check_program(Some(&sources), set, &mut diags);
    assert!(
        checked.is_some(),
        "unexpected diagnostics: {:?}",
        diags.items()
    );

    let gen_src = "\
module Main
struct User
  id: Int
end
fn implicit_order(b: B, a: A) : (A, B)
  (a, b)
end
fn explicit_order[Key, Val](k: Key, v: Val) : (Key, Val) where Key: Equal + Text, Val: Text
  (k, v)
end
fn main() : Result(Int, Text)
  _ = implicit_order[Text, Int](\"x\", 2)
  _ = explicit_order[Int, Text](1, \"y\")
  Ok(2)
end
";
    let mut s2 = SourceMap::new();
    let mut d2 = DiagBag::new();
    s2.add_bytes("main.mo", gen_src.as_bytes()).expect("add");
    let m2 = load_program_sources(&mut s2, None, &mut d2).expect("load");
    let c2 = check_program(Some(&s2), m2, &mut d2).expect("check");
    assert_eq!(
        c2.entry.result,
        crate::checked::CheckedEntryResult::ResultStatus
    );
    let imp_fn = c2
        .functions
        .iter()
        .find(|f| c2.interfaces.symbol(f.symbol).name == "implicit_order")
        .expect("implicit_order");
    let imp_sig = &c2.signatures.functions[imp_fn.signature.index()];
    let param_names: Vec<&str> = imp_sig
        .type_parameters
        .iter()
        .map(|&tid| c2.signatures.types.get(tid).name.as_str())
        .collect();
    assert_eq!(param_names, vec!["B", "A"]);

    for (src, expected_code) in [
        (
            "module Main\nstruct User\n  id: Int\nend\nfn f[User](u: Usre) : User\n  u\nend\nfn main()\nend\n",
            ErrorCode::TypeName,
        ),
        (
            "module Main\nfn f(n: Int) : Int\n  case n\n    else: 0\n    1: 1\n  end\nend\nfn main()\nend\n",
            ErrorCode::PatternFields,
        ),
        (
            "module Main\nfn f(b: Bool) : Int\n  case b\n    true: 1\n    false: 0\n    else: 2\n  end\nend\nfn main()\nend\n",
            ErrorCode::PatternFields,
        ),
        (
            "module Main\nability Ab\n  fn show(self: Self) : Text\nend\nstruct S\n  x: Int\nend\nfn g[T](v: T) : Text where T: Ab\n  v.show\nend\nfn main()\n  _ = g(S(x: 1))\nend\n",
            ErrorCode::AbilityMissing,
        ),
        (
            "module Main\nability Ab\n  fn show(self: Self) : Text\nend\nstruct S\n  x: Int\nend\nfn show(s: S) : Int\n  s.x\nend\nfn g[T](v: T) : Text where T: Ab\n  v.show\nend\nfn main()\n  _ = g(S(x: 1))\nend\n",
            ErrorCode::AbilityCustomizer,
        ),
        (
            "module Main\nfn keep(f: fn()) : fn()\n  f\nend\nfn run(c: Console) : fn()\n  keep(fn() c.print(\"x\") end)\nend\nfn main()\nend\n",
            ErrorCode::CapabilityCapture,
        ),
        (
            "module Main\nstruct S\n  kind: Text as \"\"\nend\nfn main()\nend\n",
            ErrorCode::SourceStruct,
        ),
        (
            "module Main\nenum E\n  A as \"\"\nend\nfn main()\nend\n",
            ErrorCode::SourceEnum,
        ),
        (
            "module Main\nstruct S\n  a: Text as \"same\"\n  b: Int as \"same\"\nend\nfn main()\nend\n",
            ErrorCode::FieldRepeated,
        ),
        (
            "module Main\nstruct S\n  kind: Text\n  other: Int as \"kind\"\nend\nfn main()\nend\n",
            ErrorCode::FieldRepeated,
        ),
        (
            "module Main\nenum E\n  Item(a: Int as \"dup\", dup: Text)\nend\nfn main()\nend\n",
            ErrorCode::FieldRepeated,
        ),
        (
            "module Main\nenum E\n  Alpha as \"same\"\n  Beta as \"same\"\nend\nfn main()\nend\n",
            ErrorCode::CaseClash,
        ),
        (
            "module Main\nenum E\n  Alpha\n  Beta as \"Alpha\"\nend\nfn main()\nend\n",
            ErrorCode::CaseClash,
        ),
        (
            "module Main\nfn main()\n  _ = 1e400\nend\n",
            ErrorCode::LiteralRange,
        ),
        (
            "module Main\nfn f(x: Float) : Int\n  case x\n    1e-6: 1\n    _: 2\n  end\nend\n",
            ErrorCode::SourcePattern,
        ),
        (
            "module Main\nfn main()\n  _ = {b'a': 1, 97: 2}\nend\n",
            ErrorCode::MapKeyRepeated,
        ),
        (
            "module Main\nfn main()\n  stop 42\nend\n",
            ErrorCode::TypeMismatch,
        ),
    ] {
        let mut sm = SourceMap::new();
        let mut db = DiagBag::new();
        sm.add_bytes("main.mo", src.as_bytes()).expect("add");
        if let Some(ms) = load_program_sources(&mut sm, None, &mut db) {
            assert!(check_program(Some(&sm), ms, &mut db).is_none());
        }
        assert!(
            db.items().iter().any(|d| d.code == expected_code),
            "expected {expected_code:?}, got {:?} for:\n{src}",
            db.items()
        );
    }
}

#[test]
fn message_types_reject_nested_authority_but_allow_reply_handles() {
    for (payload, valid) in [
        ("Pid(ProcessId)", true),
        ("MonitorRef", true),
        ("Mailbox(Int)", false),
        ("Pid(Files)", false),
        ("fn() : Int", false),
        ("List(Network)", false),
    ] {
        let source = format!(
            "module Main\nstruct Box(T)\n  item: T\nend\nfn identity(p: Pid(Box({payload}))) : Pid(Box({payload}))\n  p\nend\nfn main()\nend\n"
        );
        let (_, diags) = check_inline_program(&source, false);
        assert_eq!(!diags.has_any(), valid, "{payload}: {:?}", diags.items());
        if !valid {
            assert_eq!(diags.items()[0].code, ErrorCode::CapabilityCapture);
        }
    }
}

#[test]
fn processes_ceiling_covers_spawn_and_unused_dependency_fields() {
    let ws = TempDir::new("process-ceiling");
    let entry = ws.write(
        "app/main.mo",
        b"module Main\nuse Worker\nfn main() : Int\n  Worker.value()\nend\n",
    );
    for declaration in [
        "struct Hidden\n  inbox: Mailbox(Int)\nend",
        "fn launch(p: Processes)\n  _ = Processes.spawn[Int](p, Process.SpawnOptions(mailbox_capacity: 1, max_heap_bytes: 4096), fn(inbox) inbox.close end) or stop \"spawn\"\nend",
    ] {
        ws.write(
            "dep/worker.mo",
            format!("module Worker\nexpose value\n{declaration}\nfn value() : Int\n  1\nend\n")
                .as_bytes(),
        );
        for (allow, valid) in [("[]", false), ("[\"Processes\"]", true)] {
            ws.write("app/mo.toml",format!("[package]\nname = \"app\"\n[dependencies]\nworker = {{ path = \"../dep\", allow = {allow} }}\n").as_bytes());
            let out = run_stage(
                entry.to_str().unwrap(),
                &LoadOptions::default(),
                CheckStage::Full,
            );
            assert_eq!(out.ok(), valid, "{:?}", out.diags.items());
            if !valid {
                assert_eq!(
                    out.diags.items()[0].code,
                    ErrorCode::CapabilityCeiling,
                    "{:?}",
                    out.diags.items()
                );
            }
        }
    }
}

#[test]
fn process_cases_keep_their_module_in_expressions_and_patterns() {
    let source = r#"module Main
use Process as P
fn errors() : (P.SendError, P.ProcessError, P.ReceiveError, P.AskError, NetworkError)
  send = P.Dead
  process = P.NotAlive
  receive = P.TimedOut
  ask = P.AskTimedOut
  network = case Network.Closed
    Network.TimedOut: Network.Closed
    Network.Closed: Network.TimedOut
    else: Network.UnknownHost(host: "test")
  end
  other = case receive
    P.TimedOut: P.Closed
    P.Closed: P.TimedOut
  end
  (send, process, other, ask, network)
end
fn main()
end
"#;
    for input in [
        source.to_owned(),
        source
            .replace("Process as P", "Process")
            .replace("P.", "Process."),
    ] {
        let (program, diags) = check_inline_program(&input, true);
        assert!(program.is_some() && !diags.has_any(), "{:?}", diags.items());
    }
    let (_, diags) = check_inline_program(
        "module Main\nenum First\n  Dead\nend\nenum Second\n  Dead\nend\nfn main()\nend\n",
        false,
    );
    assert_eq!(diags.items()[0].code, ErrorCode::CaseClash);
}

#[test]
fn process_stop_spelling_preserves_stop_expression() {
    let source = r#"module Main
fn main(processes: Processes)
  processes.stop_process(processes.self_id, 1.second) or stop "failed"
  Processes.stop_process(processes, processes.self_id, 1.second) or stop "failed"
  Unit
end
"#;
    let (program, diags) = check_inline_program(source, true);
    assert!(program.is_some() && !diags.has_any(), "{:?}", diags.items());
    let (_, diags) = check_inline_program(&source.replace("stop_process", "stop"), true);
    assert!(diags.has_any());
}

#[test]
fn spawn_checks_nested_handles_and_simulation_is_spec_only() {
    for (ty, valid) in [
        ("Mailbox(Int)", false),
        ("Files.File", false),
        ("Connection", false),
        ("Sqlite.Database", false),
        ("Command.Process", false),
        ("Random", false),
        ("Network", true),
        ("Processes", true),
        ("Pid(Int)", true),
    ] {
        let import = if ty == "Command.Process" {
            "use Command\n"
        } else {
            ""
        };
        let source = format!(
            "module Main\n{import}use Process as P\nstruct Box(T)\n  item: T\nend\nfn consume[T](item: T)\n  _ = item\nend\nfn launch(p: Processes, box: Box({ty})) : Result(Pid(Int), P.SpawnError)\n  P.spawn[Int](p, fn(inbox)\n    consume(box)\n    inbox.close\n  end)\nend\nfn main()\nend\n"
        );
        let (_, diags) = check_inline_program(&source, true);
        assert_eq!(!diags.has_any(), valid, "{ty}: {:?}", diags.items());
        if !valid {
            assert_eq!(
                diags.items()[0].code,
                ErrorCode::CapabilityCapture,
                "{ty}: {:?}",
                diags.items()
            );
        }
    }
    let (_, diags) = check_inline_program(
        "module Main\nfn make() : Processes\n  Processes.simulated(1)\nend\nfn main()\nend\n",
        true,
    );
    assert_eq!(diags.items()[0].code, ErrorCode::FakeOutsideSpec);
}

#[test]
fn generic_process_boundaries_propagate_through_wrappers() {
    for (operation, ty, valid) in [
        ("capture", "Network", true),
        ("capture", "Mailbox(Int)", false),
        ("message", "Pid(Int)", true),
        ("message", "Network", false),
    ] {
        let source = format!(
            r#"module Main
use Process as P
fn consume[T](x: T)
  _ = x
end
fn capture[T](p: Processes, x: T)
  _ = P.spawn[Int](p, fn(inbox)
    consume(x)
    inbox.close
  end) or stop "spawn"
end
fn message[T](p: Processes, x: T)
  (pid, inbox) = Processes.open_mailbox[T](p, 1) or stop "open"
  pid.send(x) or stop "send"
  inbox.close
end
fn forward[T](p: Processes, x: T)
  {operation}(p, x)
end
fn use_value(p: Processes, x: {ty})
  forward(p, x)
end
fn main()
end
"#
        );
        let (_, diags) = check_inline_program(&source, true);
        assert_eq!(
            !diags.has_any(),
            valid,
            "{operation} {ty}: {:?}",
            diags.items()
        );
        if !valid {
            assert_eq!(diags.items()[0].code, ErrorCode::CapabilityCapture);
        }
    }
}

#[test]
fn type_error_inside_lambda_in_loop_restores_loop_depth_without_panicking() {
    let source = r#"module Main
use Process
fn broken(processes: Processes)
  for _ in 0..2
    _ = Process.spawn[Unit](processes, fn(_in)
      processes.stop_process(processes.self_id, 0.seconds) or Unit
    end) or stop "spawn"
  end
end
fn main()
end
"#;
    let (_, diags) = check_inline_program(source, true);
    assert!(diags.has_any());
    assert_eq!(diags.items()[0].code, ErrorCode::ConditionType);
}

#[test]
fn generic_and_higher_order_promises_enforce_spawn_and_message_confinement() {
    let bad_generic_spec = r#"module Main
use Process
fn passthrough[T](x: T) : T
  promise "spawns T and opens Mailbox(T)"
    (Processes.open_mailbox[T](Processes.simulated(1), 1) is Ok(_)) and
    (Process.spawn[Unit](Processes.simulated(1), fn(inbox)
      _ = x
      inbox.close
    end) is Ok(_))
  end
  x
end
test "rejects Mailbox(Int) through generic promise"
  procs = Processes.simulated(1)
  (_, mb) = Processes.open_mailbox[Int](procs, 1) or stop "open"
  mb2 = passthrough(mb)
  mb2.close
end
"#;
    let (_, diags) = check_inline_program(bad_generic_spec, true);
    assert!(diags.has_any());
    assert!(
        diags
            .items()
            .iter()
            .any(|d| d.code == ErrorCode::CapabilityCapture)
    );

    let bad_promise_escape = r#"module Main
use Process
fn run_local(procs: Processes, w: fn(Mailbox(Unit)) : Unit) : Int
  promise "spawns w"
    Process.spawn[Unit](procs, w) is Ok(_)
  end
  (_, mb) = Processes.open_mailbox[Unit](procs, 1) or stop "open"
  w(mb)
  0
end
test "rejects single-owner capture when promise spawns parameter"
  procs = Processes.simulated(1)
  rng = Random.seeded(1)
  _ = run_local(procs, fn(inbox)
    _ = rng.int(1, 6)
    inbox.close
  end)
end
"#;
    let (_, diags2) = check_inline_program(bad_promise_escape, true);
    assert!(diags2.has_any());
    assert_eq!(diags2.items()[0].code, ErrorCode::CapabilityCapture);
}

#[test]
fn http_server_confinement_rejects_single_owner_captures_messages_and_prod_fakes() {
    let single_owner_types = [
        "HttpServer.Listener",
        "HttpServer.Exchange",
        "HttpServer.BodyReader",
        "HttpServer.BodyWriter",
        "HttpServer.SseStream",
        "HttpServer.WebSocket",
    ];
    for ty in single_owner_types {
        let msg_src = format!(
            r#"module Main
use HttpServer
fn bad(p: Processes, x: {ty})
  (_, mb) = Processes.open_mailbox[{ty}](p, 1) or stop "open"
  mb.close
  _ = x
end
fn main()
end
"#
        );
        let (_, diags) = check_inline_program(&msg_src, true);
        assert!(
            diags
                .items()
                .iter()
                .any(|d| d.code == ErrorCode::CapabilityCapture),
            "expected CapabilityCapture for Pid/Mailbox of {ty}, got {:?}",
            diags.items()
        );

        let spawn_src = format!(
            r#"module Main
use HttpServer
use Process
fn bad(p: Processes, x: {ty})
  _ = Process.spawn[Unit](p, fn(inbox)
    _ = x
    inbox.close
  end) or stop "spawn"
end
fn main()
end
"#
        );
        let (_, diags2) = check_inline_program(&spawn_src, true);
        assert!(
            diags2
                .items()
                .iter()
                .any(|d| d.code == ErrorCode::CapabilityCapture),
            "expected CapabilityCapture for spawn capturing {ty}, got {:?}",
            diags2.items()
        );
    }

    let accept_spawn_capture = r#"module Main
use HttpServer
fn bad(listener: HttpServer.Listener, procs: Processes, db: Sqlite.Database)
  _ = listener.accept_spawn(procs, 1.second, fn(_ex)
    _ = db
    Unit
  end) or stop "accept"
end
fn main()
end
"#;
    let (_, diags3) = check_inline_program(accept_spawn_capture, true);
    assert!(
        diags3
            .items()
            .iter()
            .any(|d| d.code == ErrorCode::CapabilityCapture),
        "expected CapabilityCapture for accept_spawn capturing Sqlite.Database, got {:?}",
        diags3.items()
    );

    let start_capture = r#"module Main
use HttpServer
fn bad(http: HttpServer, procs: Processes, db: Sqlite.Database)
  _ = HttpServer.start(http, procs, HttpServer.config("127.0.0.1", 0), fn(_ex)
    _ = db
    Unit
  end) or stop "start"
end
fn main()
end
"#;
    let (_, diags4) = check_inline_program(start_capture, true);
    assert!(
        diags4
            .items()
            .iter()
            .any(|d| d.code == ErrorCode::CapabilityCapture),
        "expected CapabilityCapture for HttpServer.start capturing Sqlite.Database, got {:?}",
        diags4.items()
    );

    let prod_fake = r#"module Main
use HttpServer
fn main()
  _ = HttpServer.fake()
end
"#;
    let (_, diags5) = check_inline_program(prod_fake, true);
    assert!(
        diags5
            .items()
            .iter()
            .any(|d| d.code == ErrorCode::FakeOutsideSpec),
        "expected FakeOutsideSpec for HttpServer.fake() in main, got {:?}",
        diags5.items()
    );

    let prod_open_fake = r#"module Main
use HttpServer
fn main(http: HttpServer)
  _ = http.open_fake(8080, "GET", "/", [], [], Bytes.empty, 1.second) or stop "fake"
end
"#;
    let (_, diags6) = check_inline_program(prod_open_fake, true);
    assert!(
        diags6
            .items()
            .iter()
            .any(|d| d.code == ErrorCode::FakeOutsideSpec),
        "expected FakeOutsideSpec for HttpServer.open_fake in main, got {:?}",
        diags6.items()
    );

    let ws = TempDir::new("http_server_ceiling");
    ws.write("dep/mo.toml", b"[package]\nname = \"dep\"\n");
    let entry = ws.write(
        "app/main.mo",
        b"module Main\nuse ServerDep\nfn main() : Int\n  ServerDep.value()\nend\n",
    );
    for declaration in [
        "fn bind(http: HttpServer)\n  _ = http.allow_bind(\"127.0.0.1\", 8080)\nend",
        "struct Hidden\n  listener: HttpServer.Listener\nend",
        "struct HiddenEx\n  ex: HttpServer.Exchange\nend",
    ] {
        ws.write(
            "dep/server-dep.mo",
            format!(
                "module ServerDep\nexpose value\nuse HttpServer\n{declaration}\nfn value() : Int\n  1\nend\n"
            )
            .as_bytes(),
        );
        for (allow, valid) in [("[]", false), ("[\"HttpServer\"]", true)] {
            ws.write(
                "app/mo.toml",
                format!(
                    "[package]\nname = \"app\"\n[dependencies]\ndep = {{ path = \"../dep\", allow = {allow} }}\n"
                )
                .as_bytes(),
            );
            let out = run_stage(
                entry.to_str().unwrap(),
                &LoadOptions::default(),
                CheckStage::Full,
            );
            assert_eq!(
                out.ok(),
                valid,
                "{declaration} allow={allow}: {:?}",
                out.diags.items()
            );
            if !valid {
                assert_eq!(
                    out.diags.items()[0].code,
                    ErrorCode::CapabilityCeiling,
                    "{:?}",
                    out.diags.items()
                );
            }
        }
    }

    let (_, missing_use_ty) = check_inline_program(
        "module Main\nfn f(_h: HttpServer.HttpServer) : Int\n  1\nend\n",
        true,
    );
    assert_eq!(missing_use_ty.items()[0].code, ErrorCode::TypeName);

    let (_, missing_use_ctor) = check_inline_program(
        "module Main\nfn f() : Int\n  case HttpServer.WsText(\"hi\")\n    HttpServer.WsText(s): s.byte_count\n    else: 0\n  end\nend\n",
        true,
    );
    assert_eq!(missing_use_ctor.items()[0].code, ErrorCode::ImportMissing);
}

#[test]
fn stdlib_type_privacy_name_clash_qualified_ability_and_record_update() {
    let (_, priv_nat) = check_inline_program(
        "module Main\nuse Regex { match_captures }\nfn f() : Int\n  1\nend\n",
        true,
    );
    assert_eq!(priv_nat.items()[0].code, ErrorCode::ImportPrivate);

    let (_, priv_qual) = check_inline_program(
        "module Main\nuse Regex\nfn f() : Int\n  Regex.match_captures(\"(\", \"a\", 1).size\nend\n",
        true,
    );
    assert_eq!(priv_qual.items()[0].code, ErrorCode::NameUnknown);

    let (_, priv_ty) = check_inline_program(
        "module Main\nuse Json { Token }\nfn f() : Int\n  1\nend\n",
        true,
    );
    assert_eq!(priv_ty.items()[0].code, ErrorCode::ImportPrivate);

    let (_, case_clash) = check_inline_program(
        "module Main\nuse Regex { RegexError }\nuse Command { CommandError }\nfn f() : Int\n  1\nend\n",
        true,
    );
    assert_eq!(case_clash.items()[0].code, ErrorCode::NameClash);

    let (_, local_clash) = check_inline_program(
        "module Main\nuse Regex { Match }\nstruct Match\n  x: Int\nend\n",
        true,
    );
    assert_eq!(local_clash.items()[0].code, ErrorCode::NameClash);

    let (ok_ability, ability_diags) = check_inline_program(
        "module Main\nuse Crypto { CryptoError }\nfn f(e: CryptoError) : Text\n  CryptoError.to_text(e)\nend\n",
        true,
    );
    assert!(ok_ability.is_some(), "{:?}", ability_diags.items());

    let (ok_with, with_diags) = check_inline_program(
        "module Main\nuse Command { Output }\nfn bump(o: Output) : Output\n  o with { status: 1 }\nend\n",
        true,
    );
    assert!(ok_with.is_some(), "{:?}", with_diags.items());
}

#[test]
fn prelude_hygiene_qualifies_entry_kind_and_file_error_cases() {
    let user_domain = r##"module Main
struct Link
  url: Text
end
struct File
  name: Text
end
struct Folder
  name: Text
end
struct Other
  tag: Text
end
enum AppError
  NotFound
  NotAllowed
  NotText
  Failed(reason: Text)
end
fn demo(k: EntryKind, fe: FileError) : (Link, File, Folder, Other, AppError, Text)
  ek = case k
    EntryKind.File: "f"
    EntryKind.Folder: "d"
    EntryKind.Link: "l"
    EntryKind.Other: "o"
  end
  msg = case fe
    FileError.NotFound(path: p): p
    FileError.NotAllowed(path: p): p
    FileError.NotText(path: p): p
    FileError.Failed(path: p, reason: _): p
  end
  (
    Link(url: "https://example.com"),
    File(name: "a"),
    Folder(name: "b"),
    Other(tag: "c"),
    NotFound,
    "#{ek}:#{msg}:#{EntryKind.Folder.to_text}:#{FileError.NotFound(path: "x").to_text}"
  )
end
"##;
    let (prog, diags) = check_inline_program(user_domain, true);
    assert!(
        prog.is_some() && !diags.has_any(),
        "user Link/File/Folder/Other and NotFound/NotAllowed/NotText/Failed must compile cleanly: {:?}",
        diags.items()
    );

    for unqualified in [
        "module Main\nfn f() : EntryKind\n  Link\nend\n",
        "module Main\nfn f() : EntryKind\n  Folder\nend\n",
        "module Main\nfn f() : FileError\n  NotFound(path: \"a\")\nend\n",
        "module Main\nfn f() : FileError\n  Failed(path: \"a\", reason: \"b\")\nend\n",
    ] {
        let (bad, bad_diags) = check_inline_program(unqualified, true);
        assert!(bad.is_none(), "expected error for {unqualified}");
        assert_eq!(
            bad_diags.items()[0].code,
            ErrorCode::NameUnknown,
            "expected NameUnknown (E0050) for {unqualified}, got {:?}",
            bad_diags.items()
        );
    }
}

#[test]
fn diverging_if_and_case_statements_default_to_unit_without_e0054() {
    let valid = r##"module Main

fn guard_if(flag: Bool) : Int
  if flag
    return 1
  else
    return 2
  end
end

fn guard_if_stmt(flag: Bool, other: Bool) : Int
  if other
    if flag
      return 10
    else
      return 20
    end
  end
  30
end

fn guard_case_stmt(opt: Option(Int), outer: Bool) : Int
  if outer
    case opt
      Some(n): return n
      None: return -1
    end
  end
  0
end

fn loop_diverge(limit: Int) : Int
  var i = 0
  while i < limit
    i += 1
    if i == 3
      break
    else
      continue
    end
  end
  i
end

fn case_in_loop(items: List(Option(Int))) : Int
  var seen = 0
  for item in items
    case item
      Some(_): break
      None: continue
    end
  end
  seen
end

fn stop_branches(flag: Bool) : Int
  if flag
    stop "a"
  else
    stop "b"
  end
  0
end

fn take_text(s: Text) : Text
  s
end

fn bound_diverge_polymorphic(flag: Bool, opt: Option(Int)) : Text
  z = case opt
    Some(_): return "some"
    None: return "none"
  end
  _ = take_text(z)
  w = if flag
    return "yes"
  else
    return "no"
  end
  take_text(w)
end

fn nested_diverge(a: Bool, b: Bool) : Int
  if a
    if b
      return 1
    else
      return 2
    end
  else
    case Some(3)
      Some(n): return n
      None: stop "impossible"
    end
  end
  99
end
"##;
    let (prog, diags) = check_inline_program(valid, true);
    assert!(
        prog.is_some() && !diags.has_any(),
        "diverging if/case statements must type-check without E0054: {:?}",
        diags.items()
    );

    let (bad, bad_diags) = check_inline_program("module Main\nfn f()\n  _items = []\nend\n", true);
    assert!(bad.is_none());
    assert_eq!(bad_diags.items()[0].code, ErrorCode::CannotInfer);
}
