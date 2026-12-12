use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use mo_base::{
    DiagBag, Diagnostic, Label, SourceError, SourceMap, Span, module_path, utf8::is_valid_utf8,
};
use mo_def::ErrorCode;
use mo_def::limits::{
    MO_CLI_CHECK_SIZE, MO_LIMIT_DEPENDENCIES, MO_LIMIT_FILE_SIZE, MO_LIMIT_FILES,
    MO_LIMIT_LIBRARY_ENTRIES, MO_LIMIT_MANIFEST_SIZE, MO_LIMIT_PATH_SIZE,
};
use mo_syntax::{
    ModuleSyntax, NodeId, ParseOptions, ParsedHeader, SyntaxKind, SyntaxTree,
    parse_module_with_options, read_header_with_options,
};
use sha2::{Digest, Sha256};

use crate::embedded::{
    EmbeddedLibrary, EmbeddedSource, default_embedded_library, default_library_root,
};
use crate::ids::ModuleId;
use crate::packages::{
    GitDependency, GitSelector, LOCK_FILE, LockEntry, SemVer, VENDOR_FOLDER, git_rev_allowed,
    git_subdir_allowed, git_url_allowed, kebab_to_cap_case, normalize_dep_key, read_lock,
    select_lock, tree_sha256, vendor_folder,
};
use crate::types::{capability_allowed, is_capability_name};

pub const ON_USE_LIBRARY_MODULES: [&str; 28] = [
    "BTreeMap",
    "Base64",
    "Cli",
    "Command",
    "Compress",
    "Crypto",
    "Csv",
    "Date",
    "Http",
    "HttpServer",
    "Json",
    "Mcp",
    "Ndjson",
    "Network",
    "Path",
    "PriorityQueue",
    "Process",
    "Regex",
    "Sqlite",
    "Supervisor",
    "Task",
    "Toml",
    "Tz",
    "Unicode16",
    "Url",
    "Uuid",
    "Web",
    "Websocket",
];

#[must_use]
pub fn is_loaded_on_use(name: &str) -> bool {
    ON_USE_LIBRARY_MODULES.contains(&name)
}

#[must_use]
pub fn is_reserved_on_use(name: &str) -> bool {
    is_loaded_on_use(name)
}

fn file_loaded_on_use(relative: &str) -> bool {
    for &name in &ON_USE_LIBRARY_MODULES {
        if let Ok(path) = module_path(name.as_bytes())
            && path.as_str() == relative
        {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone)]
pub enum LibraryMode {
    None,
    Directory(PathBuf),
    Embedded {
        library: &'static EmbeddedLibrary,
        entry_root: Option<PathBuf>,
    },
}

impl LibraryMode {
    #[must_use]
    pub fn default_embedded() -> Self {
        Self::Embedded {
            library: default_embedded_library(),
            entry_root: default_library_root(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoadOptions {
    pub library: LibraryMode,
    pub upgrade: bool,
    pub syntax_arena_limit: usize,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self {
            library: LibraryMode::default_embedded(),
            upgrade: false,
            syntax_arena_limit: MO_CLI_CHECK_SIZE as usize,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoadedPackageDep {
    pub key: String,
    pub target: usize,
    pub allow: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct LoadedPackage {
    pub name: Option<String>,
    pub version: Option<String>,
    pub prefix: String,
    pub real_dir: Vec<u8>,
    pub src: Option<String>,
    pub allow: Option<Vec<String>>,
    pub deps: Vec<LoadedPackageDep>,
}

#[derive(Debug, Clone)]
pub struct MvsSnapshot {
    pub lock_root: Option<PathBuf>,
    pub requirements: Vec<GitDependency>,
    pub incompatible_git: Option<String>,
}

#[must_use]
pub fn is_black_box_test_path(path: &[u8]) -> bool {
    let base = match path.iter().rposition(|&b| b == b'/' || b == b'\\') {
        Some(pos) => &path[pos + 1..],
        None => path,
    };
    base.len() > b"_test.mo".len() && base.ends_with(b"_test.mo")
}

fn entry_matches_module_path(entry: &[u8], expected_rel: &[u8]) -> bool {
    let a = entry.len();
    let b = expected_rel.len();
    if a < b {
        return false;
    }
    if a > b && entry[a - b - 1] != b'/' {
        return false;
    }
    let suffix = &entry[a - b..];
    if suffix == expected_rel {
        return true;
    }
    if expected_rel.ends_with(b"-test.mo") && suffix.ends_with(b"_test.mo") {
        let prefix_len = b - b"-test.mo".len();
        return suffix[..prefix_len] == expected_rel[..prefix_len];
    }
    false
}

#[derive(Debug, Clone)]
pub struct LoadedModule {
    pub id: ModuleId,
    pub name: String,
    pub local_name: String,
    pub file: u32,
    pub library: bool,
    pub is_black_box_test: bool,
    pub package: Option<usize>,
    pub uses: Vec<ModuleId>,
    pub syntax: Arc<ModuleSyntax>,
}

impl LoadedModule {
    #[must_use]
    pub fn is_dependency(&self) -> bool {
        self.package.is_some_and(|pkg| pkg != 0)
    }
}

#[derive(Debug, Clone)]
pub struct ModuleSet {
    pub root: String,
    pub root_bytes: Vec<u8>,
    pub modules: Vec<LoadedModule>,
    pub order: Vec<ModuleId>,
    pub manifests: Vec<String>,
    pub packages: Vec<LoadedPackage>,
    pub arena_remaining: usize,
}

impl ModuleSet {
    #[must_use]
    pub fn len(&self) -> usize {
        self.modules.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }

    #[must_use]
    pub fn module(&self, id: ModuleId) -> &LoadedModule {
        &self.modules[id.index()]
    }

    #[must_use]
    pub fn find_by_name(&self, name: &str) -> Option<ModuleId> {
        self.modules.iter().find(|m| m.name == name).map(|m| m.id)
    }
}

#[derive(Debug, Clone)]
struct DepPackage {
    real_dir: Vec<u8>,
    src_override: String,
    pkg_name: Option<String>,
    pkg_version: Option<String>,
    dep_key_hint: String,
    canonical_prefix: String,
    bundle_prefix: Option<String>,
    bundle_allow: Option<Vec<String>>,
    pending_manifest: Option<(Vec<u8>, ParsedManifest)>,
    git_meta: Option<GitMeta>,
    root_slash: Vec<Vec<u8>>,
    real_roots: Vec<Vec<u8>>,
    local_modules: HashMap<String, usize>,
    dep_records: Vec<LoadedPackageDep>,
    confined: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
enum DepSource {
    Path(String),
    Git {
        git: String,
        subdir: Option<String>,
        selector: GitSelector,
    },
}

#[derive(Debug, Clone)]
struct ParsedDep {
    key: String,
    source: DepSource,
    src: Option<String>,
    allow: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
struct ParsedManifest {
    entry: Option<String>,
    pkg_name: Option<String>,
    pkg_version: Option<String>,
    bundle_prefix: Option<String>,
    bundle_allow: Option<Vec<String>>,
    deps: Vec<ParsedDep>,
}

type FoundModule = (Vec<u8>, Option<Vec<u8>>, usize, String);
type StreamTarget = (String, Option<String>, (u64, Option<u64>));
type GitIdentity = (String, Option<String>, String);
type GitMeta = (GitIdentity, String);
type FetchedGitDep = (Vec<u8>, GitMeta);
type ManifestObserver<'a> = dyn FnMut(&Path, Option<&[u8]>) + 'a;

#[derive(Debug)]
struct PendingModule {
    name: String,
    local_name: String,
    header: ParsedHeader,
    file: u32,
    library: bool,
    pkg: Option<usize>,
    uses: Vec<ModuleId>,
    state: u8,
}

#[derive(Default)]
pub struct SyntaxCache {
    files: HashMap<Vec<u8>, CachedSyntax>,
}

struct CachedSyntax {
    file: u32,
    hash: [u8; 32],
    syntax: Arc<ModuleSyntax>,
}

#[derive(Default)]
struct StdlibCache {
    files: Mutex<HashMap<Vec<u8>, CachedSyntax>>,
}

static STDLIB_CACHE: OnceLock<StdlibCache> = OnceLock::new();

struct Loader<'s, 'd> {
    sources: &'s mut SourceMap,
    diags: &'d mut DiagBag,
    items: Vec<PendingModule>,
    stdlib_index: HashMap<String, usize>,
    entry_local_modules: HashMap<String, usize>,
    entry_pkg_name: Option<String>,
    entry_pkg_version: Option<String>,
    entry_dep_records: Vec<LoadedPackageDep>,
    root: Vec<u8>,
    real_root: Option<Vec<u8>>,
    real_library: Option<Vec<u8>>,
    real_entry: Option<Vec<u8>>,
    entry_library_rel: Option<String>,
    embedded: Option<&'static EmbeddedLibrary>,
    deps: Vec<DepPackage>,
    lock_root: Option<Vec<u8>>,
    lock: Option<Vec<LockEntry>>,
    staged_vendor: Option<PathBuf>,
    verified_folders: HashMap<String, bool>,
    git_deps: Vec<GitDependency>,
    collect_git: bool,
    root_path_overrides: HashMap<String, usize>,
    deferring_root_paths: bool,
    root_rev_overrides: HashMap<(String, Option<String>), String>,
    root_streams: HashSet<StreamTarget>,
    incompatible_git: Option<String>,
    manifests: Vec<String>,
    observe_manifest: Option<&'s mut ManifestObserver<'s>>,
    memory_only: bool,
    virtual_bundle: bool,
    virtual_files: HashMap<Vec<u8>, u32>,
    precomputed_ceilings: Option<Vec<Option<Vec<String>>>>,
    upgrade: bool,
    arena_remaining: usize,
    overlay: Vec<(Vec<u8>, &'s [u8])>,
    syntax_cache: Option<&'s mut SyntaxCache>,
    #[cfg(test)]
    library_entries_limit: u64,
}

impl<'s, 'd> Loader<'s, 'd> {
    fn new(
        sources: &'s mut SourceMap,
        diags: &'d mut DiagBag,
        embedded: Option<&'static EmbeddedLibrary>,
        memory_only: bool,
        upgrade: bool,
        arena_limit: usize,
    ) -> Self {
        Self {
            sources,
            diags,
            items: Vec::new(),
            stdlib_index: HashMap::new(),
            entry_local_modules: HashMap::new(),
            entry_pkg_name: None,
            entry_pkg_version: None,
            entry_dep_records: Vec::new(),
            root: Vec::new(),
            real_root: None,
            real_library: None,
            real_entry: None,
            entry_library_rel: None,
            embedded,
            deps: Vec::new(),
            lock_root: None,
            lock: None,
            staged_vendor: None,
            verified_folders: HashMap::new(),
            git_deps: Vec::new(),
            collect_git: false,
            root_path_overrides: HashMap::new(),
            deferring_root_paths: false,
            root_rev_overrides: HashMap::new(),
            root_streams: HashSet::new(),
            incompatible_git: None,
            manifests: Vec::new(),
            observe_manifest: None,
            memory_only,
            virtual_bundle: false,
            virtual_files: HashMap::new(),
            precomputed_ceilings: None,
            upgrade,
            arena_remaining: arena_limit,
            overlay: Vec::new(),
            syntax_cache: None,
            #[cfg(test)]
            library_entries_limit: MO_LIMIT_LIBRARY_ENTRIES,
        }
    }

    fn report(
        &mut self,
        code: ErrorCode,
        span: Span,
        message: &str,
        reason: Option<&str>,
        label: Option<&str>,
    ) {
        self.report_bytes(code, span, message, reason, label.map(str::as_bytes));
    }

    fn report_bytes(
        &mut self,
        code: ErrorCode,
        span: Span,
        message: &str,
        reason: Option<&str>,
        label: Option<&[u8]>,
    ) {
        let mut diag = Diagnostic::new(code, span, message);
        if let Some(lbl) = label {
            diag = diag.with_primary_text(lbl);
        }
        if let Some(r) = reason {
            diag = diag.with_reason(r);
        }
        let _ = self.diags.push(diag);
    }

    fn source_error(&mut self, error: SourceError, path: &[u8], span: Span) {
        let (code, message, reason) = match error {
            SourceError::Unreadable(_) => (
                ErrorCode::ModuleMissing,
                "a module's file can't be read",
                Some("Every module is found from its name under the root folder (reference 2.1)."),
            ),
            SourceError::FileTooBig => (ErrorCode::FileTooBig, "a source file is too big", None),
            SourceError::ProgramTooBig => (
                ErrorCode::ProgramTooBig,
                "the program's source is too big",
                None,
            ),
            SourceError::TooManyFiles => (
                ErrorCode::TooManyFiles,
                "the program has too many source files",
                None,
            ),
            SourceError::PathTooLong => (
                ErrorCode::PathTooLong,
                "a source file's path is too long",
                None,
            ),
        };
        self.report_bytes(code, span, message, reason, Some(path));
    }

    fn path_text(
        &mut self,
        tree: &SyntaxTree,
        path_node: NodeId,
        filename: bool,
    ) -> Option<String> {
        let limit = MO_LIMIT_PATH_SIZE as usize;
        let node = tree.node(path_node);
        let mut dotted = String::new();
        for (i, child) in node.children.iter().enumerate() {
            let cid = (*child)?;
            let part = tree.node_text(cid)?;
            if part.len() > limit.saturating_sub(dotted.len()) {
                self.report(
                    ErrorCode::PathTooLong,
                    node.span,
                    "a module's path is too long",
                    None,
                    None,
                );
                return None;
            }
            if let Ok(s) = std::str::from_utf8(part) {
                dotted.push_str(s);
            } else {
                dotted.push_str(&String::from_utf8_lossy(part));
            }
            if i + 1 < node.children.len() {
                if dotted.len() == limit {
                    self.report(
                        ErrorCode::PathTooLong,
                        node.span,
                        "a module's path is too long",
                        None,
                        None,
                    );
                    return None;
                }
                dotted.push('.');
            }
        }
        if filename {
            match module_path(dotted.as_bytes()) {
                Ok(mp) => Some(mp.into_string()),
                Err(_) => {
                    self.report(
                        ErrorCode::PathTooLong,
                        node.span,
                        "a module's path is too long",
                        None,
                        None,
                    );
                    None
                }
            }
        } else {
            Some(dotted)
        }
    }

    fn normal_path(&mut self, bytes: &[u8]) -> Option<Vec<u8>> {
        let limit = MO_LIMIT_PATH_SIZE as usize;
        let mut out = Vec::with_capacity(bytes.len().min(limit));
        let mut i = 0usize;
        if bytes.first() == Some(&b'/') {
            out.push(b'/');
            i = 1;
        }
        while i < bytes.len() {
            if bytes[i] == b'/' {
                i += 1;
                continue;
            }
            let start = i;
            while i < bytes.len() && bytes[i] != b'/' {
                i += 1;
            }
            let part = &bytes[start..i];
            if part == b"." {
                continue;
            }
            if !out.is_empty() && !out.ends_with(b"/") {
                if out.len() == limit {
                    self.report(
                        ErrorCode::PathTooLong,
                        Span::NONE,
                        "a source file's path is too long",
                        None,
                        None,
                    );
                    return None;
                }
                out.push(b'/');
            }
            if part.len() > limit.saturating_sub(out.len()) {
                self.report(
                    ErrorCode::PathTooLong,
                    Span::NONE,
                    "a source file's path is too long",
                    None,
                    None,
                );
                return None;
            }
            out.extend_from_slice(part);
        }
        Some(out)
    }

    fn real_path(&mut self, path: &[u8], origin: Span, folder: bool) -> Option<Vec<u8>> {
        let target: Cow<'_, Path> = if path.is_empty() {
            Cow::Borrowed(Path::new("."))
        } else {
            bytes_to_path(path)
        };
        match canonicalize_path(&target) {
            Some(resolved) => Some(resolved),
            None => {
                if folder {
                    self.report_bytes(
                        ErrorCode::LibraryUnreadable,
                        origin,
                        "the library folder can't be inspected",
                        None,
                        Some(path),
                    );
                } else {
                    self.source_error(
                        SourceError::Unreadable("cannot resolve path".to_string()),
                        path,
                        origin,
                    );
                }
                None
            }
        }
    }

    fn join(&mut self, root: &[u8], relative: &[u8], span: Span) -> Option<Vec<u8>> {
        let limit = MO_LIMIT_PATH_SIZE as usize;
        if root.len().saturating_add(relative.len()) > limit {
            self.report(
                ErrorCode::PathTooLong,
                span,
                "a source file's path is too long",
                None,
                None,
            );
            return None;
        }
        let mut out = Vec::with_capacity(root.len() + relative.len());
        out.extend_from_slice(root);
        out.extend_from_slice(relative);
        Some(out)
    }

    fn ensure_trailing_slash(&mut self, dir: &[u8]) -> Option<Vec<u8>> {
        if dir.ends_with(b"/") {
            self.join(dir, b"", Span::NONE)
        } else {
            self.join(dir, b"/", Span::NONE)
        }
    }

    fn find_stdlib(&self, name: &str) -> Option<usize> {
        self.stdlib_index.get(name).copied()
    }

    fn find_in_pkg(&self, pkg: Option<usize>, local_name: &str) -> Option<usize> {
        match pkg {
            None => self.stdlib_index.get(local_name).copied(),
            Some(0) => self.entry_local_modules.get(local_name).copied(),
            Some(p) => self.deps[p - 1].local_modules.get(local_name).copied(),
        }
    }

    fn insert_in_pkg(&mut self, pkg: Option<usize>, local_name: String, id: usize) {
        match pkg {
            None => {
                self.stdlib_index.insert(local_name, id);
            }
            Some(0) => {
                self.entry_local_modules.insert(local_name, id);
            }
            Some(p) => {
                self.deps[p - 1].local_modules.insert(local_name, id);
            }
        }
    }

    fn index_module_pkg(
        &mut self,
        file: u32,
        expected: Option<&str>,
        origin: Span,
        library: bool,
        pkg: Option<usize>,
    ) -> Option<usize> {
        let before = self.diags.len();
        let opts = ParseOptions {
            arena_limit: self.arena_remaining,
            ..ParseOptions::default()
        };
        let parsed = read_header_with_options(self.sources, file, self.diags, opts)?;
        self.arena_remaining = self
            .arena_remaining
            .saturating_sub(parsed.tree.used_bytes());
        if self.diags.len() != before || self.diags.dropped() != 0 {
            return None;
        }
        let header_path_span = parsed.tree.node(parsed.header.path).span;
        let local_name = self.path_text(&parsed.tree, parsed.header.path, false)?;
        if let Some(exp) = expected
            && local_name != exp
        {
            let diag = Diagnostic::new(
                ErrorCode::ModuleName,
                origin,
                "the module's name doesn't match its file",
            )
            .with_primary_text(exp)
            .with_reason(
                "Each part of a module's name becomes a lowercase folder or file name \
                 with hyphens between words (reference 2.1).",
            )
            .with_secondary(Label::with_text(
                header_path_span,
                "the module declares this name",
            ));
            let _ = self.diags.push(diag);
            return None;
        }
        let stdlib_conflict = self.find_stdlib(&local_name);
        let local_conflict = if library {
            self.items
                .iter()
                .position(|item| !item.library && item.local_name == local_name)
        } else {
            self.find_in_pkg(pkg, &local_name)
        };
        if stdlib_conflict.is_some()
            || local_conflict.is_some()
            || (!library && is_reserved_on_use(&local_name))
        {
            if !library && stdlib_conflict.is_none() && local_conflict.is_some() {
                self.report(
                    ErrorCode::ModuleReserved,
                    header_path_span,
                    "a program can't declare two modules with the same name",
                    Some("Two source files in the same package declare the same module name."),
                    Some(&local_name),
                );
                return None;
            }
            let conflict = match stdlib_conflict.or(local_conflict) {
                Some(prev) if library && !self.items[prev].library => {
                    let prev_mod = &self.items[prev];
                    prev_mod.header.tree.node(prev_mod.header.header.path).span
                }
                _ => header_path_span,
            };
            self.report(
                ErrorCode::ModuleReserved,
                conflict,
                "a program can't declare a library module's name",
                Some("A program can't declare a module with a library module's name (reference 10.3)."),
                Some(&local_name),
            );
            return None;
        }
        let use_count = parsed.tree.node(parsed.header.uses).children.len();
        let id = self.items.len();
        self.insert_in_pkg(pkg, local_name.clone(), id);
        self.items.push(PendingModule {
            name: local_name.clone(),
            local_name,
            header: parsed,
            file,
            library,
            pkg,
            uses: vec![ModuleId(0); use_count],
            state: 0,
        });
        Some(id)
    }

    fn index_module(
        &mut self,
        file: u32,
        expected: Option<&str>,
        origin: Span,
        library: bool,
    ) -> Option<usize> {
        self.index_module_pkg(
            file,
            expected,
            origin,
            library,
            if library { None } else { Some(0) },
        )
    }

    fn read_module_in_root(
        &mut self,
        file_path: &[u8],
        confine_root: Option<&[u8]>,
        expected: Option<&str>,
        origin: Span,
        library: bool,
        pkg: Option<usize>,
    ) -> Option<usize> {
        if self.virtual_bundle && !library {
            let norm = self.normal_path(file_path)?;
            if let Some(root) = confine_root
                && !is_under_root_lex(root, &norm, true)
            {
                self.report_bytes(
                    ErrorCode::ModuleOutsideRoot,
                    origin,
                    "a module's file is outside its root folder",
                    None,
                    Some(file_path),
                );
                return None;
            }
            let Some(&file) = self.virtual_files.get(&norm) else {
                self.source_error(
                    SourceError::Unreadable("missing virtual bundle module".to_string()),
                    file_path,
                    origin,
                );
                return None;
            };
            return self.index_module_pkg(file, expected, origin, false, pkg);
        }
        if expected.is_some() || (library && self.real_library.is_some()) {
            let root = if library {
                self.real_library.as_deref()
            } else {
                confine_root
            };
            let Some(root) = root else {
                self.report_bytes(
                    ErrorCode::ModuleOutsideRoot,
                    origin,
                    "a module's file is outside its root folder",
                    None,
                    Some(file_path),
                );
                return None;
            };
            let root_owned = root.to_vec();
            let real = self.real_path(file_path, origin, false)?;
            if !is_strictly_under_root(&root_owned, &real) {
                self.report_bytes(
                    ErrorCode::ModuleOutsideRoot,
                    origin,
                    "a module's file is outside its root folder",
                    None,
                    Some(file_path),
                );
                return None;
            }
        }
        let unsaved = (!self.overlay.is_empty())
            .then(|| canonicalize_path(&bytes_to_path(file_path)))
            .flatten()
            .and_then(|real| {
                self.overlay
                    .iter()
                    .find(|(path, _)| *path == real)
                    .map(|(_, text)| text.to_vec())
            });
        let read = match unsaved {
            Some(text) => self.sources.add_bytes(file_path.to_vec(), text),
            None => read_regular_file_into_sources(self.sources, file_path),
        };
        let file = match read {
            Ok(id) => id,
            Err(err) => {
                self.source_error(err, file_path, origin);
                return None;
            }
        };
        self.index_module_pkg(file, expected, origin, library, pkg)
    }

    fn read_module(
        &mut self,
        file_path: &[u8],
        expected: Option<&str>,
        origin: Span,
        library: bool,
    ) -> Option<usize> {
        let confine_root = self.real_root.clone();
        self.read_module_in_root(
            file_path,
            confine_root.as_deref(),
            expected,
            origin,
            library,
            if library { None } else { Some(0) },
        )
    }

    fn read_embedded_module(
        &mut self,
        src: &EmbeddedSource,
        expected: Option<&str>,
        origin: Span,
    ) -> Option<usize> {
        let virtual_path = self.join(b"<lib>/", src.path.as_bytes(), origin)?;
        let file = match self
            .sources
            .add_bytes(virtual_path.clone(), src.bytes.to_vec())
        {
            Ok(id) => id,
            Err(err) => {
                self.source_error(err, &virtual_path, origin);
                return None;
            }
        };
        self.index_module(file, expected, origin, true)
    }

    fn library_files(&mut self, root: &[u8]) -> bool {
        let mut pending: Vec<Vec<u8>> = vec![root.to_vec()];
        let mut files: Vec<Vec<u8>> = Vec::new();
        let mut entries: u64 = 0;

        while let Some(path) = pending.pop() {
            let suffix: &[u8] = if !path.is_empty() && path.ends_with(b"/") {
                b""
            } else {
                b"/"
            };
            let Some(prefix) = self.join(&path, suffix, Span::NONE) else {
                return false;
            };
            let dir = match fs::read_dir(bytes_to_path(&path)) {
                Ok(d) => d,
                Err(_) => {
                    self.report_bytes(
                        ErrorCode::LibraryUnreadable,
                        Span::NONE,
                        "the library folder can't be inspected",
                        None,
                        Some(&path),
                    );
                    return false;
                }
            };
            for entry_res in dir {
                let entry = match entry_res {
                    Ok(e) => e,
                    Err(_) => {
                        self.report_bytes(
                            ErrorCode::LibraryUnreadable,
                            Span::NONE,
                            "the library folder can't be inspected",
                            None,
                            Some(&path),
                        );
                        return false;
                    }
                };
                let name_os = entry.file_name();
                let name = os_str_to_bytes(&name_os);
                if name == b"." || name == b".." {
                    continue;
                }
                entries += 1;
                #[cfg(test)]
                let max_entries = self.library_entries_limit;
                #[cfg(not(test))]
                let max_entries = MO_LIMIT_LIBRARY_ENTRIES;
                if entries > max_entries {
                    self.report_bytes(
                        ErrorCode::LibraryTooBig,
                        Span::NONE,
                        "the library has too many directory entries",
                        None,
                        Some(root),
                    );
                    return false;
                }
                let Some(full) = self.join(&prefix, &name, Span::NONE) else {
                    return false;
                };
                let meta = match fs::symlink_metadata(bytes_to_path(&full)) {
                    Ok(m) => m,
                    Err(_) => {
                        self.report_bytes(
                            ErrorCode::LibraryUnreadable,
                            Span::NONE,
                            "the library folder can't be inspected",
                            None,
                            Some(&full),
                        );
                        return false;
                    }
                };
                if meta.file_type().is_dir() {
                    pending.push(full);
                } else {
                    let ft = meta.file_type();
                    if (!ft.is_file() && !ft.is_symlink()) || !full.ends_with(b".mo") {
                        continue;
                    }
                    if (files.len() as u64) == MO_LIMIT_FILES - 1 {
                        self.report_bytes(
                            ErrorCode::TooManyFiles,
                            Span::NONE,
                            "the program has too many source files",
                            None,
                            Some(root),
                        );
                        return false;
                    }
                    files.push(full);
                }
            }
        }

        files.sort();
        let root_len = root.len();
        for file_path in files {
            if let Some(real_entry) = &self.real_entry
                && let Some(resolved) = canonicalize_path(&bytes_to_path(&file_path))
                && resolved == *real_entry
            {
                continue;
            }
            let mut actual_bytes = &file_path[root_len..];
            while let Some(rest) = actual_bytes.strip_prefix(b"/") {
                actual_bytes = rest;
            }
            if let Ok(actual_str) = std::str::from_utf8(actual_bytes)
                && file_loaded_on_use(actual_str)
            {
                continue;
            }
            let Some(id) = self.read_module(&file_path, None, Span::NONE, true) else {
                return false;
            };
            let (header_path_span, relative) = {
                let item = &self.items[id];
                let tree = &item.header.tree;
                let pnode = item.header.header.path;
                let span = tree.node(pnode).span;
                let rel = extract_path_text(tree, pnode, true);
                (span, rel)
            };
            let Some(relative) = relative else {
                self.report(
                    ErrorCode::PathTooLong,
                    header_path_span,
                    "a module's path is too long",
                    None,
                    None,
                );
                return false;
            };
            if actual_bytes != relative.as_bytes() {
                self.report(
                    ErrorCode::ModuleName,
                    header_path_span,
                    "the module's name doesn't match its file",
                    Some(
                        "Each part of a module's name becomes a lowercase folder or file \
                         name with hyphens between words (reference 2.1).",
                    ),
                    Some(&relative),
                );
                return false;
            }
        }
        true
    }

    fn embedded_library_files(&mut self, embedded: &'static EmbeddedLibrary) -> bool {
        for src in embedded.files {
            if self.entry_library_rel.as_deref() == Some(src.path) {
                continue;
            }
            if file_loaded_on_use(src.path) {
                continue;
            }
            let Some(id) = self.read_embedded_module(src, None, Span::NONE) else {
                return false;
            };
            let (header_path_span, relative) = {
                let item = &self.items[id];
                let tree = &item.header.tree;
                let pnode = item.header.header.path;
                let span = tree.node(pnode).span;
                let rel = extract_path_text(tree, pnode, true);
                (span, rel)
            };
            let Some(relative) = relative else {
                self.report(
                    ErrorCode::PathTooLong,
                    header_path_span,
                    "a module's path is too long",
                    None,
                    None,
                );
                return false;
            };
            if src.path != relative {
                self.report(
                    ErrorCode::ModuleName,
                    header_path_span,
                    "the module's name doesn't match its file",
                    Some(
                        "Each part of a module's name becomes a lowercase folder or file \
                         name with hyphens between words (reference 2.1).",
                    ),
                    Some(&relative),
                );
                return false;
            }
        }
        true
    }

    fn manifest_error(
        &mut self,
        manifest_path: &[u8],
        message: &str,
        reason: Option<&str>,
    ) -> bool {
        let mut shown = manifest_path.to_vec();
        if let Some(real_root) = self.real_root.clone() {
            let rlen = real_root.len();
            if manifest_path.starts_with(&real_root) && manifest_path.get(rlen) == Some(&b'/') {
                let root_prefix = self.root.clone();
                if let Some(rel) = self.join(&root_prefix, &manifest_path[rlen + 1..], Span::NONE) {
                    shown = rel;
                }
            }
        }
        self.report_bytes(
            ErrorCode::PackageManifest,
            Span::NONE,
            message,
            reason,
            Some(&shown),
        );
        false
    }

    fn virtual_dir_exists(&self, dir: &[u8]) -> bool {
        let norm_dir = dir.strip_suffix(b"/").unwrap_or(dir);
        if norm_dir.is_empty() {
            return !self.virtual_files.is_empty();
        }
        self.virtual_files
            .keys()
            .any(|k| is_under_root_lex(norm_dir, k, true))
    }

    fn read_manifest_bytes(&mut self, manifest_path: &[u8]) -> Option<Vec<u8>> {
        let raw = if self.virtual_bundle {
            let norm = join_lexical_path(b"", manifest_path)?;
            let &file = self.virtual_files.get(&norm)?;
            let bytes = self.sources.get(file)?.bytes();
            if (bytes.len() as u64) > MO_LIMIT_MANIFEST_SIZE {
                self.manifest_error(manifest_path, "mo.toml exceeds 64 KiB", None);
                return None;
            }
            bytes.to_vec()
        } else {
            let path = bytes_to_path(manifest_path);
            if let Some(observer) = self.observe_manifest.as_deref_mut() {
                observer(&path, None);
            }
            let file = match open_regular_nonblocking(&path) {
                Ok(f) => f,
                Err(ManifestOpenError::NotRegular) => {
                    self.manifest_error(manifest_path, "mo.toml is not a regular file", None);
                    return None;
                }
                Err(ManifestOpenError::Unreadable) => {
                    self.manifest_error(manifest_path, "mo.toml can't be read", None);
                    return None;
                }
            };
            let meta = match file.metadata() {
                Ok(m) if m.is_file() => m,
                _ => {
                    self.manifest_error(manifest_path, "mo.toml is not a regular file", None);
                    return None;
                }
            };
            if meta.len() > MO_LIMIT_MANIFEST_SIZE {
                self.manifest_error(manifest_path, "mo.toml exceeds 64 KiB", None);
                return None;
            }
            let mut raw = Vec::new();
            if file
                .take(MO_LIMIT_MANIFEST_SIZE + 1)
                .read_to_end(&mut raw)
                .is_err()
            {
                self.manifest_error(manifest_path, "mo.toml can't be read", None);
                return None;
            }
            if (raw.len() as u64) > MO_LIMIT_MANIFEST_SIZE {
                self.manifest_error(manifest_path, "mo.toml exceeds 64 KiB", None);
                return None;
            }
            if let Some(observer) = self.observe_manifest.as_deref_mut() {
                observer(&path, Some(&raw));
            }
            raw
        };
        if (self.manifests.len() as u64) < MO_LIMIT_DEPENDENCIES + 1 {
            self.manifests
                .push(String::from_utf8_lossy(manifest_path).into_owned());
        }
        Some(raw)
    }

    fn is_forbidden_exec_key(name: &str) -> bool {
        name.split('.').any(|seg| {
            matches!(
                seg.to_ascii_lowercase().as_str(),
                "build" | "hooks" | "scripts" | "postinstall" | "preinstall" | "macros"
            )
        })
    }

    fn parse_manifest_bytes(&mut self, manifest_path: &[u8], raw: &[u8]) -> Option<ParsedManifest> {
        if raw.contains(&0) {
            self.manifest_error(manifest_path, "mo.toml contains a NUL byte", None);
            return None;
        }
        if !is_valid_utf8(raw) {
            self.manifest_error(manifest_path, "mo.toml is not valid UTF-8", None);
            return None;
        }
        let Ok(text) = std::str::from_utf8(raw) else {
            self.manifest_error(manifest_path, "mo.toml is not valid UTF-8", None);
            return None;
        };

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Section {
            None,
            Package,
            Deps,
        }

        let mut section = Section::None;
        let mut seen_pkg = false;
        let mut pkg_name: Option<String> = None;
        let mut pkg_version: Option<String> = None;
        let mut entry = None;
        let mut seen_mo = false;
        let mut bundle_prefix = None;
        let mut bundle_allow = None;
        let mut seen_deps = false;
        let mut deps: Vec<ParsedDep> = Vec::new();

        for raw_line in text.split('\n') {
            let line_full = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let lb = line_full.as_bytes();

            let mut in_quotes = false;
            let mut clean_end = lb.len();
            let mut i = 0usize;
            while i < lb.len() {
                let c = lb[i];
                if !in_quotes && c == b'#' {
                    clean_end = i;
                    break;
                }
                if (c < 0x20 && c != b'\t') || c == 0x7f {
                    self.manifest_error(
                        manifest_path,
                        "mo.toml contains an invalid control byte",
                        None,
                    );
                    return None;
                }
                if c == b'"' {
                    in_quotes = !in_quotes;
                } else if in_quotes && c == b'\\' && i + 1 < lb.len() {
                    i += 1;
                }
                i += 1;
            }
            if in_quotes {
                self.manifest_error(manifest_path, "unterminated string in mo.toml", None);
                return None;
            }

            let trimmed = line_full[..clean_end].trim_matches([' ', '\t']);
            if trimmed.is_empty() {
                continue;
            }
            let bytes = trimmed.as_bytes();
            if bytes[0] == b'[' {
                if *bytes.last().unwrap_or(&0) != b']' {
                    self.manifest_error(
                        manifest_path,
                        "malformed section header in mo.toml",
                        Some("Write [package] or [dependencies] on its own line."),
                    );
                    return None;
                }
                let sec_name = trimmed[1..trimmed.len() - 1].trim_matches([' ', '\t']);
                match sec_name {
                    "package" => {
                        if seen_pkg {
                            self.manifest_error(
                                manifest_path,
                                "duplicate [package] section in mo.toml",
                                None,
                            );
                            return None;
                        }
                        seen_pkg = true;
                        section = Section::Package;
                    }
                    "dependencies" => {
                        if seen_deps {
                            self.manifest_error(
                                manifest_path,
                                "duplicate [dependencies] section in mo.toml",
                                None,
                            );
                            return None;
                        }
                        seen_deps = true;
                        section = Section::Deps;
                    }
                    _ if Self::is_forbidden_exec_key(sec_name) => {
                        self.manifest_error(
                            manifest_path,
                            "build scripts, hooks, and macros are forbidden in mo.toml",
                            Some(
                                "Mo permits zero build-time code execution (Layer 0); only [package] and [dependencies] are allowed.",
                            ),
                        );
                        return None;
                    }
                    _ => {
                        self.manifest_error(
                            manifest_path,
                            "unknown section in mo.toml",
                            Some("Only [package] and [dependencies] are supported in mo.toml."),
                        );
                        return None;
                    }
                }
                continue;
            }

            if section == Section::None {
                self.manifest_error(
                    manifest_path,
                    "keys in mo.toml must appear under [package] or [dependencies]",
                    None,
                );
                return None;
            }

            let mut p = 0usize;
            let Some(key) = toml_parse_bare_key(trimmed, &mut p) else {
                self.manifest_error(manifest_path, "invalid key in mo.toml", None);
                return None;
            };
            toml_skip_ws(bytes, &mut p);
            if p >= bytes.len() || bytes[p] != b'=' {
                self.manifest_error(manifest_path, "expected '=' after key in mo.toml", None);
                return None;
            }
            p += 1;
            toml_skip_ws(bytes, &mut p);

            match section {
                Section::None => unreachable!(),
                Section::Package => {
                    if Self::is_forbidden_exec_key(key) {
                        self.manifest_error(
                            manifest_path,
                            "build scripts, hooks, and macros are forbidden in mo.toml",
                            Some(
                                "Mo permits zero build-time code execution (Layer 0); supported [package] keys are name, version, entry and mo.",
                            ),
                        );
                        return None;
                    }
                    let Some(val) = toml_parse_string(trimmed, &mut p) else {
                        self.manifest_error(
                            manifest_path,
                            "package fields in mo.toml must be strings",
                            None,
                        );
                        return None;
                    };
                    toml_skip_ws(bytes, &mut p);
                    if p != bytes.len() {
                        self.manifest_error(
                            manifest_path,
                            "unexpected trailing tokens in mo.toml",
                            None,
                        );
                        return None;
                    }
                    if key == "name" {
                        if pkg_name.is_some() {
                            self.manifest_error(
                                manifest_path,
                                "duplicate package name in mo.toml",
                                None,
                            );
                            return None;
                        }
                        if val.is_empty() {
                            self.manifest_error(
                                manifest_path,
                                "package name in mo.toml cannot be empty",
                                None,
                            );
                            return None;
                        }
                        pkg_name = Some(val);
                    } else if key == "version" {
                        if pkg_version.is_some() {
                            self.manifest_error(
                                manifest_path,
                                "duplicate package version in mo.toml",
                                None,
                            );
                            return None;
                        }
                        if val.is_empty() {
                            self.manifest_error(
                                manifest_path,
                                "package version in mo.toml cannot be empty",
                                None,
                            );
                            return None;
                        }
                        pkg_version = Some(val);
                    } else if key == "entry" {
                        if entry.is_some() {
                            self.manifest_error(
                                manifest_path,
                                "duplicate package entry in mo.toml",
                                None,
                            );
                            return None;
                        }
                        if !val.ends_with(".mo")
                            || val.contains(['\\', ':'])
                            || val.split('/').any(|part| matches!(part, "" | ".." | "."))
                            || val.len() as u64 > MO_LIMIT_PATH_SIZE
                        {
                            self.manifest_error(
                                manifest_path,
                                "invalid package entry in mo.toml",
                                Some("Use a package-relative source path such as src/main.mo."),
                            );
                            return None;
                        }
                        entry = Some(val);
                    } else if key == "mo" {
                        if seen_mo {
                            self.manifest_error(
                                manifest_path,
                                "duplicate Mo version constraint in mo.toml",
                                None,
                            );
                            return None;
                        }
                        seen_mo = true;
                        let Some(minimum) =
                            val.strip_prefix(">=").and_then(|v| SemVer::parse(v.trim()))
                        else {
                            self.manifest_error(
                                manifest_path,
                                "invalid Mo version constraint in mo.toml",
                                Some("Use mo = \">=0.9.5\" with a three-part minimum version."),
                            );
                            return None;
                        };
                        if SemVer::parse(mo_def::MO_VERSION).is_none_or(|current| current < minimum)
                        {
                            self.manifest_error(
                                manifest_path,
                                &format!(
                                    "this package requires Mo >= {minimum}, running Mo {}",
                                    mo_def::MO_VERSION
                                ),
                                Some("Use a Mo toolchain that meets the package minimum."),
                            );
                            return None;
                        }
                    } else if self.virtual_bundle && key == "bundle-prefix" {
                        if bundle_prefix.is_some()
                            || !val.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
                            || !val.bytes().all(|b| b.is_ascii_alphanumeric())
                            || val == "UpgradeOld"
                        {
                            self.manifest_error(
                                manifest_path,
                                "invalid bundled package prefix",
                                None,
                            );
                            return None;
                        }
                        bundle_prefix = Some(val);
                    } else if self.virtual_bundle && key == "bundle-allow" {
                        let names: Vec<String> = if val.is_empty() {
                            Vec::new()
                        } else {
                            val.split(',').map(str::to_string).collect()
                        };
                        if bundle_allow.is_some() || !names.iter().all(|n| is_capability_name(n)) {
                            self.manifest_error(
                                manifest_path,
                                "invalid bundled capability ceiling",
                                None,
                            );
                            return None;
                        }
                        bundle_allow = Some(names);
                    } else {
                        self.manifest_error(
                            manifest_path,
                            "unknown key under [package] in mo.toml",
                            Some("Supported [package] keys are name, version, entry and mo."),
                        );
                        return None;
                    }
                }
                Section::Deps => {
                    let norm_key = normalize_dep_key(key);
                    if deps
                        .iter()
                        .any(|prev| normalize_dep_key(&prev.key) == norm_key)
                    {
                        self.manifest_error(
                            manifest_path,
                            "duplicate dependency key in mo.toml",
                            None,
                        );
                        return None;
                    }
                    if (deps.len() as u64) >= MO_LIMIT_DEPENDENCIES {
                        self.manifest_error(
                            manifest_path,
                            "too many dependencies in mo.toml",
                            None,
                        );
                        return None;
                    }
                    if p >= bytes.len() || bytes[p] != b'{' || *bytes.last().unwrap_or(&0) != b'}' {
                        self.manifest_error(
                            manifest_path,
                            "a dependency in mo.toml must be an inline table { path = \"...\" }",
                            None,
                        );
                        return None;
                    }
                    let inner = &trimmed[p + 1..trimmed.len() - 1];
                    let ib = inner.as_bytes();
                    let mut ip = 0usize;
                    toml_skip_ws(ib, &mut ip);
                    if ip == ib.len() {
                        self.manifest_error(
                            manifest_path,
                            "a dependency table in mo.toml requires path = \"...\"",
                            None,
                        );
                        return None;
                    }
                    let mut dep_path: Option<String> = None;
                    let mut dep_src: Option<String> = None;
                    let mut dep_allow: Option<Vec<String>> = None;
                    let mut dep_git: Option<String> = None;
                    let mut dep_rev: Option<String> = None;
                    let mut dep_version: Option<SemVer> = None;
                    let mut dep_subdir: Option<String> = None;
                    loop {
                        let Some(tkey) = toml_parse_bare_key(inner, &mut ip) else {
                            self.manifest_error(
                                manifest_path,
                                "invalid inline table key in mo.toml",
                                None,
                            );
                            return None;
                        };
                        toml_skip_ws(ib, &mut ip);
                        if ip >= ib.len() || ib[ip] != b'=' {
                            self.manifest_error(
                                manifest_path,
                                "expected '=' in dependency inline table in mo.toml",
                                None,
                            );
                            return None;
                        }
                        ip += 1;
                        toml_skip_ws(ib, &mut ip);
                        if Self::is_forbidden_exec_key(tkey) {
                            self.manifest_error(
                                manifest_path,
                                "build scripts, hooks, and macros are forbidden in mo.toml",
                                Some(
                                    "Mo permits zero build-time code execution (Layer 0); supported dependency keys are path, git, rev, version, subdir, src and allow.",
                                ),
                            );
                            return None;
                        }
                        if tkey == "allow" {
                            let Some(names) = toml_parse_string_array(inner, &mut ip) else {
                                self.manifest_error(
                                    manifest_path,
                                    "allow in mo.toml must be a list of capability names",
                                    Some("Write allow = [\"Files\", \"Clock\"], or allow = [] for none."),
                                );
                                return None;
                            };
                            if dep_allow.is_some() {
                                self.manifest_error(
                                    manifest_path,
                                    "duplicate allow key in dependency table",
                                    None,
                                );
                                return None;
                            }
                            if names.iter().any(|name| !is_capability_name(name)) {
                                self.manifest_error(
                                    manifest_path,
                                    "allow in mo.toml names something that is not a capability",
                                    Some("Capabilities are types such as Files, Network, Clock and Console (reference 11)."),
                                );
                                return None;
                            }
                            dep_allow = Some(names);
                        } else {
                            let Some(tval) = toml_parse_string(inner, &mut ip) else {
                                self.manifest_error(
                                    manifest_path,
                                    "dependency fields in mo.toml must be strings",
                                    None,
                                );
                                return None;
                            };
                            match tkey {
                                "path" => {
                                    if dep_path.is_some() {
                                        self.manifest_error(
                                            manifest_path,
                                            "duplicate path key in dependency table",
                                            None,
                                        );
                                        return None;
                                    }
                                    if tval.is_empty() {
                                        self.manifest_error(
                                            manifest_path,
                                            "dependency path in mo.toml cannot be empty",
                                            None,
                                        );
                                        return None;
                                    }
                                    dep_path = Some(tval);
                                }
                                "src" => {
                                    if dep_src.is_some() {
                                        self.manifest_error(
                                            manifest_path,
                                            "duplicate src key in dependency table",
                                            None,
                                        );
                                        return None;
                                    }
                                    if tval.is_empty() {
                                        self.manifest_error(
                                            manifest_path,
                                            "dependency src in mo.toml cannot be empty",
                                            None,
                                        );
                                        return None;
                                    }
                                    dep_src = Some(tval);
                                }
                                "git" => {
                                    if dep_git.is_some() || !git_url_allowed(&tval) {
                                        self.manifest_error(
                                            manifest_path,
                                            "git in mo.toml must be one https://, ssh:// or file:// address",
                                            None,
                                        );
                                        return None;
                                    }
                                    dep_git = Some(tval);
                                }
                                "rev" => {
                                    if dep_rev.is_some() || !git_rev_allowed(&tval) {
                                        self.manifest_error(
                                            manifest_path,
                                            "rev in mo.toml must be one tag name or commit id",
                                            None,
                                        );
                                        return None;
                                    }
                                    dep_rev = Some(tval);
                                }
                                "version" => {
                                    let parsed_ver = SemVer::parse(&tval);
                                    if dep_version.is_some() || parsed_ver.is_none() {
                                        self.manifest_error(
                                            manifest_path,
                                            "version in mo.toml must be strict X.Y.Z semantic version",
                                            Some("Write e.g. version = \"1.2.3\" without leading v."),
                                        );
                                        return None;
                                    }
                                    dep_version = parsed_ver;
                                }
                                "subdir" => {
                                    if dep_subdir.is_some() || !git_subdir_allowed(&tval) {
                                        self.manifest_error(
                                            manifest_path,
                                            "subdir in mo.toml must be a safe relative folder path",
                                            None,
                                        );
                                        return None;
                                    }
                                    dep_subdir = Some(tval);
                                }
                                _ => {
                                    self.manifest_error(
                                        manifest_path,
                                        "unknown key in dependency inline table in mo.toml",
                                        Some(
                                            "Supported dependency keys are path, git, rev, version, subdir, src and allow.",
                                        ),
                                    );
                                    return None;
                                }
                            }
                        }
                        toml_skip_ws(ib, &mut ip);
                        if ip == ib.len() {
                            break;
                        }
                        if ib[ip] != b',' {
                            self.manifest_error(
                                manifest_path,
                                "expected ',' or '}' in dependency inline table",
                                None,
                            );
                            return None;
                        }
                        ip += 1;
                        toml_skip_ws(ib, &mut ip);
                        if ip == ib.len() {
                            self.manifest_error(
                                manifest_path,
                                "trailing comma in dependency inline table in mo.toml",
                                None,
                            );
                            return None;
                        }
                    }
                    let source = match (dep_path, dep_git, dep_rev, dep_version, dep_subdir) {
                        (Some(path), None, None, None, None) => DepSource::Path(path),
                        (None, Some(git), Some(rev), None, subdir) => DepSource::Git {
                            git,
                            subdir,
                            selector: GitSelector::Rev(rev),
                        },
                        (None, Some(git), None, Some(ver), subdir) => DepSource::Git {
                            git,
                            subdir,
                            selector: GitSelector::Version(ver),
                        },
                        _ => {
                            self.manifest_error(
                                manifest_path,
                                "a dependency table in mo.toml requires path = \"...\", or git = \"...\" with version = \"...\" or rev = \"...\"",
                                None,
                            );
                            return None;
                        }
                    };
                    deps.push(ParsedDep {
                        key: key.to_string(),
                        source,
                        src: dep_src,
                        allow: dep_allow,
                    });
                }
            }
        }

        if seen_pkg && pkg_name.is_none() && bundle_prefix.is_none() {
            self.manifest_error(
                manifest_path,
                "[package] in mo.toml requires name = \"...\"",
                None,
            );
            return None;
        }
        Some(ParsedManifest {
            pkg_name,
            pkg_version,
            entry,
            bundle_prefix,
            bundle_allow,
            deps,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors path, src override, confinement root, cycle stack, and git identity checks together"
    )]
    fn resolve_dep_entry(
        &mut self,
        manifest_path: &[u8],
        real_manifest_dir: &[u8],
        dep_path: &str,
        dep_src: Option<&str>,
        dep_key: &str,
        confine: Option<&[u8]>,
        git_meta: Option<GitMeta>,
        stack_dirs: &mut Vec<Vec<u8>>,
    ) -> Option<usize> {
        let resolved_dir = if self.virtual_bundle {
            let Some(cand) = join_lexical_path(real_manifest_dir, dep_path.as_bytes()) else {
                self.manifest_error(
                    manifest_path,
                    "a dependency folder in mo.toml does not exist",
                    None,
                );
                return None;
            };
            if !self.virtual_dir_exists(&cand) {
                self.manifest_error(
                    manifest_path,
                    "a dependency folder in mo.toml does not exist",
                    None,
                );
                return None;
            }
            cand
        } else {
            let raw_dir = if dep_path.starts_with('/') {
                dep_path.as_bytes().to_vec()
            } else {
                let base_slash = self.ensure_trailing_slash(real_manifest_dir)?;
                self.join(&base_slash, dep_path.as_bytes(), Span::NONE)?
            };
            match canonicalize_path(&bytes_to_path(&raw_dir)) {
                Some(r) if fs::metadata(bytes_to_path(&r)).is_ok_and(|m| m.is_dir()) => r,
                _ => {
                    self.manifest_error(
                        manifest_path,
                        "a dependency folder in mo.toml does not exist",
                        Some(
                            "Check that each path = \"...\" under [dependencies] points to an \
                             existing folder.",
                        ),
                    );
                    return None;
                }
            }
        };
        if confine.is_some_and(|root| !is_under_root_lex(root, &resolved_dir, false)) {
            self.manifest_error(
                manifest_path,
                "a path dependency of a fetched package leaves that package's folder",
                None,
            );
            return None;
        }
        if stack_dirs.iter().any(|d| d == &resolved_dir) {
            self.manifest_error(
                manifest_path,
                "mo.toml dependencies form a cycle",
                Some("Remove the circular path dependency between mo.toml manifests."),
            );
            return None;
        }
        let mut real_roots = Vec::new();
        let mut root_slash = Vec::new();
        if let Some(src_rel) = dep_src {
            if src_rel.starts_with('/') || src_rel.contains('\\') {
                self.manifest_error(
                    manifest_path,
                    "a dependency src override in mo.toml must be a relative folder",
                    Some("Use a relative subfolder inside the dependency, such as \"src\"."),
                );
                return None;
            }
            if self.virtual_bundle {
                let Some(resolved_sub) = join_lexical_path(&resolved_dir, src_rel.as_bytes())
                else {
                    self.manifest_error(
                        manifest_path,
                        "a dependency src folder escapes its package folder",
                        None,
                    );
                    return None;
                };
                if !is_under_root_lex(&resolved_dir, &resolved_sub, false) {
                    self.manifest_error(
                        manifest_path,
                        "a dependency src folder escapes its package folder",
                        None,
                    );
                    return None;
                }
                if !self.virtual_dir_exists(&resolved_sub) {
                    self.manifest_error(
                        manifest_path,
                        "a dependency src folder in mo.toml does not exist",
                        None,
                    );
                    return None;
                }
                let sub_slash = self.ensure_trailing_slash(&resolved_sub)?;
                real_roots.push(resolved_sub);
                root_slash.push(sub_slash);
            } else {
                let dep_slash = self.ensure_trailing_slash(&resolved_dir)?;
                let sub_cand = self.join(&dep_slash, src_rel.as_bytes(), Span::NONE)?;
                let resolved_sub = match canonicalize_path(&bytes_to_path(&sub_cand)) {
                    Some(r) if fs::metadata(bytes_to_path(&r)).is_ok_and(|m| m.is_dir()) => r,
                    _ => {
                        self.manifest_error(
                            manifest_path,
                            "a dependency src folder in mo.toml does not exist",
                            None,
                        );
                        return None;
                    }
                };
                if !is_under_or_equal(&resolved_dir, &resolved_sub) {
                    self.manifest_error(
                        manifest_path,
                        "a dependency src folder escapes its package folder",
                        None,
                    );
                    return None;
                }
                let sub_slash = self.ensure_trailing_slash(&shown_from_cwd(&resolved_sub))?;
                real_roots.push(resolved_sub);
                root_slash.push(sub_slash);
            }
        } else if self.virtual_bundle {
            for sub in [b"src".as_slice(), b"lib".as_slice(), b"".as_slice()] {
                if let Some(resolved_sub) = join_lexical_path(&resolved_dir, sub)
                    && self.virtual_dir_exists(&resolved_sub)
                    && !real_roots.iter().any(|r| r == &resolved_sub)
                {
                    let sub_slash = self.ensure_trailing_slash(&resolved_sub)?;
                    real_roots.push(resolved_sub);
                    root_slash.push(sub_slash);
                }
            }
        } else {
            let dep_slash = self.ensure_trailing_slash(&resolved_dir)?;
            for sub in ["src", "lib", ""] {
                let cand = if sub.is_empty() {
                    resolved_dir.clone()
                } else {
                    self.join(&dep_slash, sub.as_bytes(), Span::NONE)?
                };
                if let Some(resolved_sub) = canonicalize_path(&bytes_to_path(&cand))
                    && fs::metadata(bytes_to_path(&resolved_sub)).is_ok_and(|m| m.is_dir())
                    && is_under_or_equal(&resolved_dir, &resolved_sub)
                    && !real_roots.iter().any(|r| r == &resolved_sub)
                {
                    let sub_slash = self.ensure_trailing_slash(&shown_from_cwd(&resolved_sub))?;
                    real_roots.push(resolved_sub);
                    root_slash.push(sub_slash);
                }
            }
        }

        let norm_src = dep_src
            .map(|_| {
                let actual = &real_roots[0];
                let suffix = actual
                    .strip_prefix(resolved_dir.as_slice())
                    .unwrap_or(actual);
                let suffix = suffix.strip_prefix(b"/").unwrap_or(suffix);
                if suffix.is_empty() {
                    ".".to_string()
                } else {
                    String::from_utf8_lossy(suffix).into_owned()
                }
            })
            .unwrap_or_default();
        for (idx, existing) in self.deps.iter().enumerate() {
            let same_dir = existing.real_dir == resolved_dir && existing.real_roots == real_roots;
            let same_git = git_meta.as_ref().is_some_and(|(gi, _)| {
                existing
                    .git_meta
                    .as_ref()
                    .is_some_and(|(other, _)| other == gi)
                    && existing.src_override == norm_src
            });
            if same_dir || same_git {
                if !self.deferring_root_paths && !self.load_pending_manifest(idx + 1, stack_dirs) {
                    return None;
                }
                return Some(idx + 1);
            }
        }
        if (self.deps.len() as u64) >= MO_LIMIT_DEPENDENCIES {
            self.manifest_error(
                manifest_path,
                "the program declares too many dependencies",
                Some("A program may load at most 64 path dependencies via mo.toml."),
            );
            return None;
        }
        let idx = self.deps.len();
        self.deps.push(DepPackage {
            real_dir: resolved_dir.clone(),
            src_override: norm_src,
            pkg_name: None,
            pkg_version: None,
            dep_key_hint: dep_key.to_string(),
            canonical_prefix: kebab_to_cap_case(dep_key),
            bundle_prefix: None,
            bundle_allow: None,
            pending_manifest: None,
            git_meta,
            root_slash,
            real_roots,
            local_modules: HashMap::new(),
            dep_records: Vec::new(),
            confined: confine.map(<[u8]>::to_vec),
        });

        let sub_manifest = if self.virtual_bundle {
            join_lexical_path(&resolved_dir, b"mo.toml")?
        } else {
            let dep_slash = self.ensure_trailing_slash(&resolved_dir)?;
            self.join(&dep_slash, b"mo.toml", Span::NONE)?
        };
        let exists = if self.virtual_bundle {
            self.virtual_files.contains_key(&sub_manifest)
        } else {
            let path = bytes_to_path(&sub_manifest);
            if let Some(observer) = self.observe_manifest.as_deref_mut() {
                observer(&path, None);
            }
            fs::metadata(path).is_ok()
        };
        if exists {
            let raw = self.read_manifest_bytes(&sub_manifest)?;
            let parsed = self.parse_manifest_bytes(&sub_manifest, &raw)?;
            let pkg = &mut self.deps[idx];
            pkg.pkg_name.clone_from(&parsed.pkg_name);
            pkg.pkg_version.clone_from(&parsed.pkg_version);
            pkg.bundle_prefix.clone_from(&parsed.bundle_prefix);
            pkg.bundle_allow.clone_from(&parsed.bundle_allow);
            pkg.pending_manifest = Some((sub_manifest, parsed));
            if !self.deferring_root_paths && !self.load_pending_manifest(idx + 1, stack_dirs) {
                return None;
            }
        }
        Some(idx + 1)
    }

    fn load_pending_manifest(&mut self, pkg: usize, stack: &mut Vec<Vec<u8>>) -> bool {
        let Some((manifest, parsed)) = self.deps[pkg - 1].pending_manifest.take() else {
            return true;
        };
        let folder = self.deps[pkg - 1].real_dir.clone();
        stack.push(folder.clone());
        let ok = self.resolve_manifest(&manifest, &folder, pkg, parsed, stack);
        stack.pop();
        ok
    }

    fn git_dependency(
        &mut self,
        manifest_path: &[u8],
        git: String,
        subdir: Option<String>,
        selector: GitSelector,
    ) -> Option<Option<FetchedGitDep>> {
        if self.virtual_bundle {
            self.manifest_error(
                manifest_path,
                "a git dependency in a source bundle must be rewritten to a bundled path",
                None,
            );
            return None;
        }
        let root = bytes_to_path(self.lock_root.as_deref()?).into_owned();
        if let GitSelector::Version(ver) = selector
            && self.git_deps.iter().any(|dep| {
                dep.git == git
                    && dep.subdir == subdir
                    && matches!(dep.selector, GitSelector::Version(prev)
                        if !ver.compatible_with(prev)
                            && !(self.root_streams.contains(&(git.clone(), subdir.clone(), ver.stream_key()))
                                && self.root_streams.contains(&(git.clone(), subdir.clone(), prev.stream_key()))))
            })
        {
            if self.collect_git {
                self.incompatible_git.get_or_insert_with(|| git.clone());
            } else {
                self.report_bytes(
                    ErrorCode::PackageManifest,
                    Span::NONE,
                    "incompatible versions required for git dependency",
                    Some(
                        "Align compatible SemVer requirements or declare explicit overrides in the root mo.toml.",
                    ),
                    Some(git.as_bytes()),
                );
                return None;
            }
        }

        if self.lock.is_none() {
            self.lock = read_lock(&root.join(LOCK_FILE));
        }
        let Some(lock) = self.lock.as_ref() else {
            self.manifest_error(
                manifest_path,
                "mo.lock can't be read; run mo deps --update to write it again",
                None,
            );
            return None;
        };

        let recorded = select_lock(lock, &git, subdir.as_deref(), &selector);

        let folder = recorded.map_or_else(
            || vendor_folder(&git, subdir.as_deref(), &selector.folder_key()),
            |entry| entry.folder.clone(),
        );
        let dir = self
            .staged_vendor
            .as_ref()
            .map(|vendor| vendor.join(&folder))
            .filter(|dir| dir.is_dir())
            .unwrap_or_else(|| root.join(VENDOR_FOLDER).join(&folder));
        let fetched = recorded.is_some_and(|entry| {
            *self
                .verified_folders
                .entry(folder)
                .or_insert_with(|| tree_sha256(&dir).is_some_and(|sha256| sha256 == entry.sha256))
        });
        if !fetched && !self.collect_git {
            self.manifest_error(
                manifest_path,
                match recorded {
                    Some(_) if dir.is_dir() => {
                        "a fetched dependency no longer matches mo.lock; run mo deps"
                    }
                    _ => "a git dependency in mo.toml has not been fetched; run mo deps",
                },
                None,
            );
            return None;
        }
        let sha256 = recorded.map_or_else(String::new, |entry| entry.sha256.clone());
        let commit = recorded.map_or_else(String::new, |entry| entry.commit.clone());

        let already_recorded = self.git_deps.iter().any(|existing| {
            existing.git == git && existing.subdir == subdir && existing.selector == selector
        });
        if !already_recorded {
            self.git_deps.push(GitDependency {
                git: git.clone(),
                subdir: subdir.clone(),
                selector,
                fetched,
            });
        }
        if !fetched {
            return Some(None);
        }
        let Some(real) = canonicalize_path(&dir) else {
            self.manifest_error(
                manifest_path,
                "a dependency folder in mo.toml does not exist",
                None,
            );
            return None;
        };
        Some(Some((real, ((git, subdir, commit), sha256))))
    }

    fn resolve_single_dep(
        &mut self,
        manifest_path: &[u8],
        real_manifest_dir: &[u8],
        declarer: usize,
        dep: &ParsedDep,
        stack_dirs: &mut Vec<Vec<u8>>,
    ) -> Option<Option<usize>> {
        let (dep_path, confine, git_meta) = match &dep.source {
            DepSource::Path(path) => {
                let confine = declarer
                    .checked_sub(1)
                    .and_then(|pkg| self.deps[pkg].confined.clone());
                (path.clone(), confine, None)
            }
            DepSource::Git {
                git,
                subdir,
                selector,
            } => {
                if declarer != 0
                    && git.starts_with("file://")
                    && self.deps[declarer - 1]
                        .git_meta
                        .as_ref()
                        .is_some_and(|((parent_url, _, _), _)| !parent_url.starts_with("file://"))
                {
                    self.manifest_error(
                        manifest_path,
                        "a remote git dependency cannot depend on a local file:// repository",
                        Some(
                            "Remote packages fetched over https:// or ssh:// may not access local host repositories via file://.",
                        ),
                    );
                    return None;
                }
                if declarer != 0
                    && let Some(&override_id) =
                        self.root_path_overrides.get(&normalize_dep_key(&dep.key))
                {
                    if stack_dirs.contains(&self.deps[override_id - 1].real_dir) {
                        self.manifest_error(
                            manifest_path,
                            "mo.toml dependencies form a cycle",
                            None,
                        );
                        return None;
                    }
                    if !self.load_pending_manifest(override_id, stack_dirs) {
                        return None;
                    }
                    return Some(Some(override_id));
                }
                let effective_selector = if declarer != 0
                    && let Some(root_rev) =
                        self.root_rev_overrides.get(&(git.clone(), subdir.clone()))
                {
                    GitSelector::Rev(root_rev.clone())
                } else {
                    selector.clone()
                };
                match self.git_dependency(
                    manifest_path,
                    git.clone(),
                    subdir.clone(),
                    effective_selector,
                )? {
                    Some((folder, meta)) => (
                        String::from_utf8_lossy(&folder).into_owned(),
                        Some(folder),
                        Some(meta),
                    ),
                    None => return Some(None),
                }
            }
        };
        let dep_id = self.resolve_dep_entry(
            manifest_path,
            real_manifest_dir,
            &dep_path,
            dep.src.as_deref(),
            &dep.key,
            confine.as_deref(),
            git_meta,
            stack_dirs,
        )?;
        Some(Some(dep_id))
    }

    fn load_manifest_recursive(
        &mut self,
        manifest_path: &[u8],
        real_manifest_dir: &[u8],
        declarer: usize,
        stack_dirs: &mut Vec<Vec<u8>>,
    ) -> bool {
        let Some(raw) = self.read_manifest_bytes(manifest_path) else {
            return false;
        };
        let Some(parsed) = self.parse_manifest_bytes(manifest_path, &raw) else {
            return false;
        };
        self.resolve_manifest(
            manifest_path,
            real_manifest_dir,
            declarer,
            parsed,
            stack_dirs,
        )
    }

    fn resolve_manifest(
        &mut self,
        manifest_path: &[u8],
        real_manifest_dir: &[u8],
        declarer: usize,
        parsed: ParsedManifest,
        stack_dirs: &mut Vec<Vec<u8>>,
    ) -> bool {
        if declarer == 0 {
            self.entry_pkg_name = parsed.pkg_name.clone();
            self.entry_pkg_version = parsed.pkg_version.clone();
            let mut rev_by_target: HashMap<(String, Option<String>), Vec<String>> = HashMap::new();
            for dep in &parsed.deps {
                if let DepSource::Git {
                    git,
                    subdir,
                    selector,
                } = &dep.source
                {
                    match selector {
                        GitSelector::Rev(r) => {
                            rev_by_target
                                .entry((git.clone(), subdir.clone()))
                                .or_default()
                                .push(r.clone());
                        }
                        GitSelector::Version(v) => {
                            self.root_streams
                                .insert((git.clone(), subdir.clone(), v.stream_key()));
                        }
                    }
                }
            }
            for (target, revs) in rev_by_target {
                let first = &revs[0];
                if revs.iter().all(|r| r == first) {
                    self.root_rev_overrides.insert(target, first.clone());
                }
            }
        }

        let mut resolved_slots: Vec<Option<usize>> = vec![None; parsed.deps.len()];
        if declarer == 0 {
            self.deferring_root_paths = true;
            for (slot, dep) in parsed.deps.iter().enumerate() {
                if !matches!(dep.source, DepSource::Path(_)) {
                    continue;
                }
                let Some(maybe_id) =
                    self.resolve_single_dep(manifest_path, real_manifest_dir, 0, dep, stack_dirs)
                else {
                    return false;
                };
                if let Some(dep_id) = maybe_id {
                    self.root_path_overrides
                        .entry(normalize_dep_key(&dep.key))
                        .or_insert(dep_id);
                    if let Some(ref pn) = self.deps[dep_id - 1].pkg_name {
                        self.root_path_overrides
                            .entry(normalize_dep_key(pn))
                            .or_insert(dep_id);
                    }
                    resolved_slots[slot] = Some(dep_id);
                }
            }
            self.deferring_root_paths = false;
            for &dep in resolved_slots.iter().flatten() {
                if !self.load_pending_manifest(dep, stack_dirs) {
                    return false;
                }
            }
            for (slot, dep) in parsed.deps.iter().enumerate() {
                if matches!(dep.source, DepSource::Path(_)) {
                    continue;
                }
                let Some(maybe_id) =
                    self.resolve_single_dep(manifest_path, real_manifest_dir, 0, dep, stack_dirs)
                else {
                    return false;
                };
                resolved_slots[slot] = maybe_id;
            }
        } else {
            for (slot, dep) in parsed.deps.iter().enumerate() {
                let Some(maybe_id) = self.resolve_single_dep(
                    manifest_path,
                    real_manifest_dir,
                    declarer,
                    dep,
                    stack_dirs,
                ) else {
                    return false;
                };
                resolved_slots[slot] = maybe_id;
            }
        }

        let mut dep_records = Vec::new();
        for (dep, maybe_id) in parsed.deps.into_iter().zip(resolved_slots) {
            let Some(dep_id) = maybe_id else {
                continue;
            };
            dep_records.push(LoadedPackageDep {
                key: dep.key,
                target: dep_id,
                allow: dep.allow,
            });
        }
        if declarer == 0 {
            self.entry_dep_records = dep_records;
        } else {
            let pkg = &mut self.deps[declarer - 1];
            pkg.dep_records = dep_records;
        }
        true
    }

    fn discover_and_load_manifest(&mut self) -> bool {
        if self.virtual_bundle {
            let Some(mut cur) = self.real_root.clone() else {
                return true;
            };
            while let Some(cand) = join_lexical_path(&cur, b"mo.toml") {
                if self.virtual_files.contains_key(&cand) {
                    self.lock_root = Some(cur.clone());
                    let mut stack_dirs = vec![cur.clone()];
                    return self.load_manifest_recursive(&cand, &cur, 0, &mut stack_dirs);
                }
                if cur.is_empty() || cur == b"/" {
                    break;
                }
                if let Some(slash) = cur.iter().rposition(|&b| b == b'/') {
                    if slash == 0 && cur.starts_with(b"/") {
                        cur.truncate(1);
                    } else {
                        cur.truncate(slash);
                    }
                } else {
                    cur.clear();
                }
            }
            return true;
        }
        if self.memory_only || self.real_entry.is_some() || self.entry_library_rel.is_some() {
            return true;
        }
        let Some(mut cur) = self.real_root.clone() else {
            return true;
        };
        loop {
            let cand = if cur == b"/" {
                b"/mo.toml".to_vec()
            } else {
                let mut v = Vec::with_capacity(cur.len() + 8);
                v.extend_from_slice(&cur);
                v.extend_from_slice(b"/mo.toml");
                v
            };
            if fs::metadata(bytes_to_path(&cand)).is_ok() {
                self.lock_root = Some(cur.clone());
                let mut stack_dirs = vec![cur.clone()];
                return self.load_manifest_recursive(&cand, &cur, 0, &mut stack_dirs);
            }
            if cur == b"/" {
                break;
            }
            let Some(slash) = cur.iter().rposition(|&b| b == b'/') else {
                break;
            };
            if slash == 0 {
                cur.truncate(1);
            } else {
                cur.truncate(slash);
            }
        }
        true
    }

    fn owned_elsewhere(&self, candidate: &[u8], pkg: usize) -> bool {
        let real = if self.virtual_bundle {
            join_lexical_path(b"", candidate)
        } else {
            canonicalize_path(&bytes_to_path(candidate))
        };
        let Some(real) = real else {
            return false;
        };
        let own = match pkg {
            0 => self.real_root.as_ref().map_or(0, Vec::len),
            _ => self.deps[pkg - 1].real_dir.len(),
        };
        self.deps
            .iter()
            .any(|dep| dep.real_dir.len() > own && is_under_root_lex(&dep.real_dir, &real, true))
    }

    fn pkg_roots(&self, pkg: usize) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        match pkg {
            0 => vec![(self.root.clone(), self.real_root.clone())],
            _ => self.deps[pkg - 1]
                .root_slash
                .iter()
                .cloned()
                .zip(self.deps[pkg - 1].real_roots.iter().cloned().map(Some))
                .collect(),
        }
    }

    fn pkg_deps(&self, pkg: usize) -> &[LoadedPackageDep] {
        match pkg {
            0 => &self.entry_dep_records,
            _ => &self.deps[pkg - 1].dep_records,
        }
    }

    fn probe_pkg_file(
        &mut self,
        pkg: usize,
        relative: &str,
        expected_local: &str,
        span: Span,
    ) -> Option<Option<FoundModule>> {
        if self.memory_only && !self.virtual_bundle {
            return Some(None);
        }
        let roots = self.pkg_roots(pkg);
        for (root_slash, real_root) in roots {
            let cand = self.join(&root_slash, relative.as_bytes(), span)?;
            if self.virtual_bundle {
                let norm = self.normal_path(&cand)?;
                if self.virtual_files.contains_key(&norm) && !self.owned_elsewhere(&norm, pkg) {
                    return Some(Some((norm, real_root, pkg, expected_local.to_string())));
                }
            } else if fs::symlink_metadata(bytes_to_path(&cand)).is_ok()
                && !self.owned_elsewhere(&cand, pkg)
            {
                return Some(Some((cand, real_root, pkg, expected_local.to_string())));
            }
        }
        Some(None)
    }

    fn resolve_use_target(
        &mut self,
        mod_id: usize,
        name: &str,
        rel_opt: Option<&str>,
        use_path_span: Span,
    ) -> Option<usize> {
        let is_lib_importer = self.items[mod_id].library;
        let mod_pkg = self.items[mod_id].pkg.unwrap_or(0);

        if is_lib_importer {
            if let Some(t) = self.find_stdlib(name) {
                return Some(t);
            }
            if is_loaded_on_use(name) {
                if self.real_library.is_some() {
                    let full = self.library_file_from_rel(rel_opt, use_path_span)?;
                    return self.read_module(&full, Some(name), use_path_span, true);
                }
                if let Some(rel) = rel_opt
                    && let Some(src) = self.embedded.and_then(|e| e.find(rel))
                {
                    return self.read_embedded_module(src, Some(name), use_path_span);
                }
            }
            if self.memory_only && !self.virtual_bundle {
                self.source_error(
                    SourceError::Unreadable("missing in-memory module".to_string()),
                    name.as_bytes(),
                    use_path_span,
                );
                return None;
            }
            let full = self.library_file_from_rel(rel_opt, use_path_span)?;
            self.report_bytes(
                ErrorCode::ModuleMissing,
                use_path_span,
                "a library module's file can't be found",
                Some(
                    "Every module is found under its root folder (reference 2.1); \
                     the toolchain library has its own root.",
                ),
                Some(&full),
            );
            return None;
        }

        if self.upgrade && name.starts_with("UpgradeOld.") {
            if let Some(t) = self.find_in_pkg(Some(mod_pkg), name) {
                return Some(t);
            }
            let src_text = format!("module {name}\n");
            let file = match self
                .sources
                .add_bytes(name.as_bytes().to_vec(), src_text.into_bytes())
            {
                Ok(id) => id,
                Err(err) => {
                    self.source_error(err, name.as_bytes(), use_path_span);
                    return None;
                }
            };
            return self.index_module_pkg(file, Some(name), use_path_span, false, Some(0));
        }

        if let Some(t) = self.find_stdlib(name) {
            return Some(t);
        }
        if is_reserved_on_use(name) {
            if self.real_library.is_some() {
                let full = self.library_file_from_rel(rel_opt, use_path_span)?;
                return self.read_module(&full, Some(name), use_path_span, true);
            }
            if let Some(rel) = rel_opt
                && let Some(src) = self.embedded.and_then(|e| e.find(rel))
            {
                return self.read_embedded_module(src, Some(name), use_path_span);
            }
        }

        let Some(relative) = rel_opt else {
            self.report(
                ErrorCode::PathTooLong,
                use_path_span,
                "a module's path is too long",
                None,
                None,
            );
            return None;
        };

        if let Some(t) = self.find_in_pkg(Some(mod_pkg), name) {
            if self
                .sources
                .get(self.items[t].file)
                .is_some_and(|sf| is_black_box_test_path(sf.path_bytes()))
            {
                self.report(
                    ErrorCode::ModuleMissing,
                    use_path_span,
                    "a black-box test module (*_test.mo) cannot be imported",
                    Some(
                        "Test-only *_test.mo boundary modules cannot be imported by other modules.",
                    ),
                    Some(name),
                );
                return None;
            }
            return Some(t);
        }
        if let Some((cand, real_root, pkg, exp)) =
            self.probe_pkg_file(mod_pkg, relative, name, use_path_span)?
        {
            return self.read_module_in_root(
                &cand,
                real_root.as_deref(),
                Some(&exp),
                use_path_span,
                false,
                Some(pkg),
            );
        }

        let (seg1, rest_opt) = match name.split_once('.') {
            Some((a, b)) => (a, Some(b)),
            None => (name, None),
        };
        let mut declared_dep = None;
        for edge in self.pkg_deps(mod_pkg) {
            if kebab_to_cap_case(&normalize_dep_key(&edge.key)) != seg1 {
                continue;
            }
            if declared_dep.is_some_and(|previous| previous != edge.target) {
                self.report(
                    ErrorCode::PackageManifest,
                    use_path_span,
                    "a namespace matches multiple dependency keys in mo.toml",
                    Some("Use dependency keys with distinct capitalized prefixes."),
                    Some(name),
                );
                return None;
            }
            declared_dep = Some(edge.target);
        }

        let direct: Vec<_> = self
            .pkg_deps(mod_pkg)
            .iter()
            .map(|dep| dep.target)
            .collect();
        if let Some(dep_id) = declared_dep {
            if let Some(rest) = rest_opt {
                if let Some(t) = self.find_in_pkg(Some(dep_id), rest) {
                    return Some(t);
                }
                if let Ok(mp) = module_path(rest.as_bytes())
                    && let Some((cand, real_root, pkg, exp)) =
                        self.probe_pkg_file(dep_id, mp.as_str(), rest, use_path_span)?
                {
                    if !self.virtual_bundle
                        && self.is_owned_elsewhere_header_match(
                            &cand,
                            mod_pkg,
                            relative,
                            name,
                            use_path_span,
                        )
                    {
                        self.report(
                            ErrorCode::PackageManifest,
                            use_path_span,
                            "a module's file is inside a dependency's folder but outside its module root",
                            None,
                            Some(name),
                        );
                        return None;
                    }
                    return self.read_module_in_root(
                        &cand,
                        real_root.as_deref(),
                        Some(&exp),
                        use_path_span,
                        false,
                        Some(pkg),
                    );
                }
            }
            if let Some(t) = self.find_in_pkg(Some(dep_id), name) {
                return Some(t);
            }
            if let Some((cand, real_root, pkg, exp)) =
                self.probe_pkg_file(dep_id, relative, name, use_path_span)?
            {
                return self.read_module_in_root(
                    &cand,
                    real_root.as_deref(),
                    Some(&exp),
                    use_path_span,
                    false,
                    Some(pkg),
                );
            }
            if rest_opt.is_none()
                && let Some(pkg_cap) = self.deps[dep_id - 1]
                    .pkg_name
                    .as_deref()
                    .map(kebab_to_cap_case)
                && pkg_cap != name
            {
                if let Some(t) = self.find_in_pkg(Some(dep_id), &pkg_cap) {
                    return Some(t);
                }
                if let Ok(mp) = module_path(pkg_cap.as_bytes())
                    && let Some((cand, real_root, pkg, exp)) =
                        self.probe_pkg_file(dep_id, mp.as_str(), &pkg_cap, use_path_span)?
                {
                    return self.read_module_in_root(
                        &cand,
                        real_root.as_deref(),
                        Some(&exp),
                        use_path_span,
                        false,
                        Some(pkg),
                    );
                }
            }
        }
        if declared_dep.is_none() || rest_opt.is_none() {
            enum DirectMatch {
                Indexed(usize),
                File(FoundModule),
            }
            let mut matched: Option<(usize, DirectMatch)> = None;
            for &dep_id in &direct {
                let candidate = if let Some(t) = self.find_in_pkg(Some(dep_id), name) {
                    Some(DirectMatch::Indexed(t))
                } else {
                    self.probe_pkg_file(dep_id, relative, name, use_path_span)?
                        .map(DirectMatch::File)
                };
                if let Some(m) = candidate {
                    if matched.as_ref().is_some_and(|(prev, _)| *prev != dep_id) {
                        self.report(
                            ErrorCode::PackageManifest,
                            use_path_span,
                            "a module is provided by multiple dependencies in mo.toml",
                            Some(
                                "Keep module namespaces distinct across \
                                 [dependencies] in mo.toml.",
                            ),
                            Some(name),
                        );
                        return None;
                    }
                    matched = Some((dep_id, m));
                }
            }
            if let Some((_, m)) = matched {
                return match m {
                    DirectMatch::Indexed(t) => Some(t),
                    DirectMatch::File((cand, real_root, pkg, exp)) => self.read_module_in_root(
                        &cand,
                        real_root.as_deref(),
                        Some(&exp),
                        use_path_span,
                        false,
                        Some(pkg),
                    ),
                };
            }
        }

        for p in 1..=self.deps.len() {
            if direct.contains(&p) || p == mod_pkg {
                continue;
            }
            let dep = &self.deps[p - 1];
            let key = dep
                .pkg_name
                .as_deref()
                .filter(|key| kebab_to_cap_case(key) == seg1)
                .or_else(|| {
                    (kebab_to_cap_case(&dep.dep_key_hint) == seg1)
                        .then_some(dep.dep_key_hint.as_str())
                })
                .map(str::to_owned);
            let mut transitive_hit = false;
            let mut missing_dep_name: Option<String> = None;
            if let Some(rest) = rest_opt
                && key.is_some()
            {
                let rest_exists = self.find_in_pkg(Some(p), rest).is_some()
                    || (module_path(rest.as_bytes()).ok().is_some_and(|mp| {
                        self.probe_pkg_file(p, mp.as_str(), rest, use_path_span)
                            .flatten()
                            .is_some()
                    }));
                if rest_exists {
                    transitive_hit = true;
                    missing_dep_name = key;
                }
            }
            if !transitive_hit {
                let full_exists = self.find_in_pkg(Some(p), name).is_some()
                    || self
                        .probe_pkg_file(p, relative, name, use_path_span)
                        .flatten()
                        .is_some();
                if full_exists {
                    transitive_hit = true;
                    missing_dep_name = self.deps[p - 1]
                        .pkg_name
                        .clone()
                        .or_else(|| Some(self.deps[p - 1].dep_key_hint.clone()));
                }
            }
            if transitive_hit {
                let dep_label = missing_dep_name.as_deref().unwrap_or(name);
                let msg = format!("this package's mo.toml does not declare dependency {dep_label}");
                self.report(
                    ErrorCode::PackageManifest,
                    use_path_span,
                    &msg,
                    Some("Declare every direct dependency under [dependencies] in mo.toml before importing from it."),
                    Some(name),
                );
                return None;
            }
        }

        if self.memory_only && !self.virtual_bundle {
            self.source_error(
                SourceError::Unreadable("missing in-memory module".to_string()),
                name.as_bytes(),
                use_path_span,
            );
            return None;
        }

        let (miss_slash, miss_real) = if mod_pkg == 0 {
            (self.root.clone(), self.real_root.clone())
        } else {
            let dep = &self.deps[mod_pkg - 1];
            (
                dep.root_slash
                    .first()
                    .cloned()
                    .unwrap_or_else(|| dep.real_dir.clone()),
                dep.real_roots.first().cloned(),
            )
        };
        let full = self.join(&miss_slash, relative.as_bytes(), use_path_span)?;
        if self.owned_elsewhere(&full, mod_pkg) {
            self.report(
                ErrorCode::PackageManifest,
                use_path_span,
                "a module's file is inside a dependency's folder but outside its module root",
                None,
                Some(name),
            );
            return None;
        }
        self.read_module_in_root(
            &full,
            miss_real.as_deref(),
            Some(name),
            use_path_span,
            false,
            Some(mod_pkg),
        )
    }

    fn is_owned_elsewhere_header_match(
        &mut self,
        cand: &[u8],
        mod_pkg: usize,
        relative: &str,
        expected_full_name: &str,
        span: Span,
    ) -> bool {
        let own_slash = if mod_pkg == 0 {
            self.root.clone()
        } else {
            let dep = &self.deps[mod_pkg - 1];
            dep.root_slash
                .first()
                .cloned()
                .unwrap_or_else(|| dep.real_dir.clone())
        };
        let Some(full) = self.join(&own_slash, relative.as_bytes(), span) else {
            return false;
        };
        if !self.owned_elsewhere(&full, mod_pkg) {
            return false;
        }
        let Some(real_full) = canonicalize_path(&bytes_to_path(&full)) else {
            return false;
        };
        let Some(real_cand) = canonicalize_path(&bytes_to_path(cand)) else {
            return false;
        };
        if real_full != real_cand {
            return false;
        }
        let mut tmp_sources = SourceMap::new();
        let Ok(fid) = read_regular_file_into_sources(&mut tmp_sources, cand) else {
            return false;
        };
        let mut tmp_diags = DiagBag::new();
        let Some(hdr) = read_header_with_options(
            &tmp_sources,
            fid,
            &mut tmp_diags,
            ParseOptions {
                arena_limit: MO_CLI_CHECK_SIZE as usize,
                ..ParseOptions::default()
            },
        ) else {
            return false;
        };
        extract_path_text(&hdr.tree, hdr.header.path, false).as_deref() == Some(expected_full_name)
    }

    fn graph(&mut self) -> Option<Vec<ModuleId>> {
        struct Frame {
            id: usize,
            use_idx: usize,
        }

        let mut stack: Vec<Frame> = Vec::new();
        let mut order: Vec<ModuleId> = Vec::new();
        let mut root = 0usize;
        while root < self.items.len() {
            if self.items[root].state != 0 {
                root += 1;
                continue;
            }
            stack.push(Frame {
                id: root,
                use_idx: 0,
            });
            self.items[root].state = 1;

            while let Some(top) = stack.last_mut() {
                let mod_id = top.id;
                let use_count = self.items[mod_id]
                    .header
                    .tree
                    .node(self.items[mod_id].header.header.uses)
                    .children
                    .len();
                if top.use_idx == use_count {
                    self.items[mod_id].state = 2;
                    order.push(ModuleId(mod_id as u32));
                    stack.pop();
                    continue;
                }
                let cur_use_idx = top.use_idx;
                top.use_idx += 1;

                let (use_path_span, name_opt, rel_opt) = {
                    let m = &self.items[mod_id];
                    let tree = &m.header.tree;
                    let uses_node = tree.node(m.header.header.uses);
                    let use_nid = uses_node.children[cur_use_idx]?;
                    let path_nid = tree.node(use_nid).children[0]?;
                    let span = tree.node(path_nid).span;
                    let name = extract_path_text(tree, path_nid, false);
                    let rel = extract_path_text(tree, path_nid, true);
                    (span, name, rel)
                };
                let Some(name) = name_opt else {
                    self.report(
                        ErrorCode::PathTooLong,
                        use_path_span,
                        "a module's path is too long",
                        None,
                        None,
                    );
                    return None;
                };

                let target_id =
                    self.resolve_use_target(mod_id, &name, rel_opt.as_deref(), use_path_span)?;
                self.items[mod_id].uses[cur_use_idx] = ModuleId(target_id as u32);

                if self.items[target_id].state == 1 {
                    let start = stack.iter().position(|f| f.id == target_id)?;
                    let mut diag = Diagnostic::new(
                        ErrorCode::ModuleCycle,
                        use_path_span,
                        "modules use each other in a cycle",
                    )
                    .with_primary_text(name)
                    .with_reason(
                        "A cycle of modules that use each other is an error (reference 10.3).",
                    );
                    for i in start..stack.len().saturating_sub(1) {
                        let from = &stack[i];
                        let next = &stack[i + 1];
                        let from_mod = &self.items[from.id];
                        let tree = &from_mod.header.tree;
                        let uses_node = tree.node(from_mod.header.header.uses);
                        if let Some(edge_nid) = uses_node.children[from.use_idx - 1]
                            && let Some(edge_path) = tree.node(edge_nid).children[0]
                        {
                            let edge_span = tree.node(edge_path).span;
                            diag = diag.with_secondary(Label::with_text(
                                edge_span,
                                self.items[next.id].local_name.as_str(),
                            ));
                        }
                    }
                    let _ = self.diags.push(diag);
                    return None;
                }

                if self.items[target_id].state == 0 {
                    self.items[target_id].state = 1;
                    stack.push(Frame {
                        id: target_id,
                        use_idx: 0,
                    });
                }
            }
            root += 1;
        }
        Some(order)
    }

    fn library_file_from_rel(&mut self, relative: Option<&str>, span: Span) -> Option<Vec<u8>> {
        let Some(relative) = relative else {
            self.report(
                ErrorCode::PathTooLong,
                span,
                "a module's path is too long",
                None,
                None,
            );
            return None;
        };
        match self.real_library.clone() {
            None => self.join(b"lib/", relative.as_bytes(), span),
            Some(real_lib) => {
                let prefix = self.join(&real_lib, b"/", span)?;
                self.join(&prefix, relative.as_bytes(), span)
            }
        }
    }

    fn load_named_library(&mut self, name: &str, file: &str) -> bool {
        if self.find_stdlib(name).is_some() {
            return true;
        }
        if let Some(real_lib) = self.real_library.clone() {
            let Some(prefix) = self.join(&real_lib, b"/", Span::NONE) else {
                return false;
            };
            let Some(full) = self.join(&prefix, file.as_bytes(), Span::NONE) else {
                return false;
            };
            return self
                .read_module(&full, Some(name), Span::NONE, true)
                .is_some();
        }
        if let Some(embedded) = self.embedded
            && let Some(src) = embedded.find(file)
        {
            return self
                .read_embedded_module(src, Some(name), Span::NONE)
                .is_some();
        }
        true
    }

    fn package_ceilings(&self) -> Vec<Option<Vec<String>>> {
        if let Some(ref precomputed) = self.precomputed_ceilings {
            return precomputed.clone();
        }
        let pkg_count = self.deps.len() + 1;
        let mut reached = vec![false; pkg_count];
        let mut fixed = vec![false; pkg_count];
        let mut ceilings: Vec<Option<Vec<String>>> = vec![Some(Vec::new()); pkg_count];
        let mut folder_caps: Vec<Option<Vec<String>>> = vec![None; pkg_count];
        reached[0] = true;
        ceilings[0] = None;
        let narrow = |current: &[String], names: &[String]| -> Vec<String> {
            current
                .iter()
                .filter(|name| capability_allowed(names, name))
                .chain(
                    names
                        .iter()
                        .filter(|name| capability_allowed(current, name)),
                )
                .cloned()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect()
        };
        let restrict = |grant: Vec<String>, cap: Option<&Vec<String>>| match cap {
            Some(cap) => narrow(&grant, cap),
            None => grant,
        };
        fn content(dep: &DepPackage) -> Option<&str> {
            dep.git_meta.as_ref().map(|(_, checksum)| checksum.as_str())
        }
        for edge in self.pkg_deps(0) {
            let names: &[String] = edge.allow.as_deref().unwrap_or(&[]);
            let sealed = &self.deps[edge.target - 1];
            let folders: Vec<&Vec<u8>> = self
                .deps
                .iter()
                .filter(|dep| {
                    dep.real_dir == sealed.real_dir
                        || content(dep).is_some_and(|sha256| Some(sha256) == content(sealed))
                })
                .map(|dep| &dep.real_dir)
                .collect();
            for (index, dep) in self.deps.iter().enumerate() {
                let target = index + 1;
                let exact_match = target == edge.target
                    || dep.real_dir == sealed.real_dir
                    || content(dep).is_some_and(|sha256| Some(sha256) == content(sealed));
                let inside_folder = folders
                    .iter()
                    .any(|folder| is_under_root_lex(folder, &dep.real_dir, false));
                if exact_match {
                    ceilings[target] = Some(match &ceilings[target] {
                        Some(current) if fixed[target] => narrow(current, names),
                        _ => names.to_vec(),
                    });
                    fixed[target] = true;
                    reached[target] = true;
                } else if inside_folder {
                    folder_caps[target] = Some(match &folder_caps[target] {
                        Some(current) => narrow(current, names),
                        None => names.to_vec(),
                    });
                }
            }
        }
        for (p, dep) in self.deps.iter().enumerate() {
            let target = p + 1;
            if fixed[target] {
                let mut eff = ceilings[target].take().unwrap_or_default();
                eff = restrict(eff, folder_caps[target].as_ref());
                eff = restrict(eff, dep.bundle_allow.as_ref());
                ceilings[target] = Some(eff);
            }
        }
        let mut changed = true;
        while changed {
            changed = false;
            for (declarer, edge) in (0..pkg_count)
                .flat_map(|decl| self.pkg_deps(decl).iter().map(move |edge| (decl, edge)))
            {
                let target = edge.target;
                if !reached[declarer] || fixed[target] {
                    continue;
                }
                let declared: &[String] = edge.allow.as_deref().unwrap_or(&[]);
                let mut grant = match &ceilings[declarer] {
                    None => declared.to_vec(),
                    Some(have) => narrow(have, declared),
                };
                grant = restrict(grant, folder_caps[target].as_ref());
                grant = restrict(grant, self.deps[target - 1].bundle_allow.as_ref());
                let next = if reached[target] {
                    narrow(ceilings[target].as_deref().unwrap_or(&[]), &grant)
                } else {
                    grant
                };
                if !reached[target] || ceilings[target].as_deref() != Some(next.as_slice()) {
                    reached[target] = true;
                    ceilings[target] = Some(next);
                    changed = true;
                }
            }
        }
        ceilings
    }

    fn populate_from_template(&mut self, tmpl: &ModuleSet) {
        self.root = tmpl.root_bytes.clone();
        self.manifests = tmpl.manifests.clone();
        if let Some(p0) = tmpl.packages.first() {
            self.real_root = Some(p0.real_dir.clone());
            self.entry_pkg_name = p0.name.clone();
            self.entry_pkg_version = p0.version.clone();
            self.entry_dep_records = p0.deps.clone();
        }
        for p in tmpl.packages.iter().skip(1) {
            self.deps.push(DepPackage {
                real_dir: p.real_dir.clone(),
                src_override: p.src.clone().unwrap_or_default(),
                pkg_name: p.name.clone(),
                pkg_version: p.version.clone(),
                dep_key_hint: p.prefix.clone(),
                canonical_prefix: p.prefix.clone(),
                bundle_prefix: None,
                bundle_allow: None,
                pending_manifest: None,
                git_meta: None,
                root_slash: Vec::new(),
                real_roots: Vec::new(),
                local_modules: HashMap::new(),
                dep_records: p.deps.clone(),
                confined: None,
            });
        }
        if !tmpl.packages.is_empty() {
            self.precomputed_ceilings =
                Some(tmpl.packages.iter().map(|p| p.allow.clone()).collect());
        }
    }

    fn assign_canonical_names(&mut self) {
        if self.precomputed_ceilings.is_none() {
            let mut identities = vec![[0u8; 32]; self.deps.len() + 1];
            let mut seen = vec![false; identities.len()];
            seen[0] = true;
            let mut queue = VecDeque::from([0]);
            while let Some(pkg) = queue.pop_front() {
                let mut edges: Vec<_> = self
                    .pkg_deps(pkg)
                    .iter()
                    .map(|dep| (normalize_dep_key(&dep.key), dep.target))
                    .collect();
                edges.sort_unstable();
                for (key, target) in edges {
                    if seen[target] {
                        continue;
                    }
                    let mut hash = Sha256::new();
                    hash.update(identities[pkg]);
                    hash.update(key.as_bytes());
                    identities[target] = hash.finalize().into();
                    seen[target] = true;
                    queue.push_back(target);
                }
            }
            let mut counts: HashMap<String, usize> = HashMap::new();
            for dep in &self.deps {
                let stem = kebab_to_cap_case(dep.pkg_name.as_deref().unwrap_or(&dep.dep_key_hint));
                *counts.entry(stem).or_insert(0) += 1;
            }
            let mut used_prefixes: HashSet<String> = HashSet::new();
            for p in 0..self.deps.len() {
                let pkg_id = p + 1;
                let base = kebab_to_cap_case(
                    self.deps[p]
                        .pkg_name
                        .as_deref()
                        .unwrap_or(&self.deps[p].dep_key_hint),
                );
                let mut prefix = if let Some(prefix) = &self.deps[p].bundle_prefix {
                    prefix.clone()
                } else if counts.get(&base).copied().unwrap_or(0) <= 1 {
                    base
                } else {
                    let mut hex_buf = String::with_capacity(6);
                    for byte in &identities[pkg_id][..3] {
                        let _ = write!(hex_buf, "{byte:02x}");
                    }
                    format!("{base}H{hex_buf}")
                };
                while !used_prefixes.insert(prefix.clone()) {
                    prefix.push('X');
                }
                self.deps[p].canonical_prefix = prefix;
            }
        }

        let mut used_names: HashSet<String> = HashSet::new();
        for item in &self.items {
            if item.library || item.pkg == Some(0) || item.pkg.is_none() {
                used_names.insert(item.name.clone());
            }
        }
        for pkg_id in 1..=self.deps.len() {
            let prefix = self.deps[pkg_id - 1].canonical_prefix.clone();
            let prefix_dot = format!("{prefix}.");
            for item in &mut self.items {
                if item.pkg != Some(pkg_id) {
                    continue;
                }
                let preferred =
                    if item.local_name == prefix || item.local_name.starts_with(&prefix_dot) {
                        item.local_name.clone()
                    } else {
                        format!("{prefix}.{}", item.local_name)
                    };
                let chosen = if !used_names.contains(&preferred) {
                    preferred
                } else {
                    let mut alt = format!("{prefix}.{}", item.local_name);
                    let mut bump = 1u32;
                    while used_names.contains(&alt) {
                        alt = format!("{prefix}.P{bump}.{}", item.local_name);
                        bump += 1;
                    }
                    alt
                };
                used_names.insert(chosen.clone());
                item.name = chosen;
            }
        }
    }

    fn parse_cached_module(&mut self, index: usize) -> Option<Arc<ModuleSyntax>> {
        let item = &self.items[index];
        let file = item.file;
        let options = ParseOptions {
            arena_limit: self.arena_remaining,
            tolerant: self.syntax_cache.is_some() && !item.library,
        };
        let before = self.diags.len();
        let source = self.sources.get(file)?;
        let mut embedded;
        let cache = if self.syntax_cache.is_some()
            && self.embedded.is_some_and(|library| {
                std::ptr::eq(library.files, default_embedded_library().files)
            })
            && source.path_bytes().starts_with(b"<lib>/")
        {
            embedded = STDLIB_CACHE
                .get_or_init(StdlibCache::default)
                .files
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Some(&mut *embedded)
        } else {
            self.syntax_cache.as_mut().map(|cache| &mut cache.files)
        };
        let syntax = if let Some(cache) = cache {
            let hash = Sha256::digest(source.bytes()).into();
            let path = source.path_bytes();
            if let Some(hit) = cache.get(path)
                && hit.file == file
                && hit.hash == hash
                && hit.syntax.tree.used_bytes() <= options.arena_limit
            {
                Arc::clone(&hit.syntax)
            } else {
                let syntax = Arc::new(parse_module_with_options(
                    self.sources,
                    file,
                    self.diags,
                    options,
                )?);
                if self.diags.len() == before {
                    cache.insert(
                        path.to_vec(),
                        CachedSyntax {
                            file,
                            hash,
                            syntax: Arc::clone(&syntax),
                        },
                    );
                } else {
                    cache.remove(path);
                }
                syntax
            }
        } else {
            Arc::new(parse_module_with_options(
                self.sources,
                file,
                self.diags,
                options,
            )?)
        };
        self.arena_remaining = self
            .arena_remaining
            .saturating_sub(syntax.tree.used_bytes());
        Some(syntax)
    }

    fn parse_modules(mut self) -> Option<ModuleSet> {
        let mut order = self.graph()?;
        let before = self.diags.len();
        let mut has_sqlite = false;
        let mut has_network = false;
        let mut parsed_syntax = Vec::with_capacity(self.items.len());

        for i in 0..self.items.len() {
            let module = self.parse_cached_module(i)?;
            if !(self.items[i].library && self.items[i].local_name == "Sqlite")
                && syntax_mentions_sqlite(&module.tree)
            {
                has_sqlite = true;
            }
            if !(self.items[i].library
                && matches!(self.items[i].local_name.as_str(), "Network" | "Http"))
                && syntax_mentions_network(&module.tree)
            {
                has_network = true;
            }
            parsed_syntax.push(module);
        }

        let need_sqlite = has_sqlite
            && (self.find_stdlib("Sqlite").is_none()
                || self.find_stdlib("Json").is_none()
                || self.find_stdlib("Date").is_none());
        let need_network = has_network
            && (self.find_stdlib("Network").is_none()
                || self.find_stdlib("Http").is_none()
                || self.find_stdlib("Json").is_none());

        if need_sqlite || need_network {
            let prev_count = self.items.len();
            if need_sqlite
                && (!self.load_named_library("Json", "json.mo")
                    || !self.load_named_library("Date", "date.mo")
                    || !self.load_named_library("Sqlite", "sqlite.mo"))
            {
                return None;
            }
            if need_network
                && (!self.load_named_library("Json", "json.mo")
                    || !self.load_named_library("Http", "http.mo")
                    || !self.load_named_library("Network", "network.mo"))
            {
                return None;
            }
            if self.items.len() > prev_count {
                for item in &mut self.items {
                    item.state = 0;
                }
                order = self.graph()?;
                for i in prev_count..self.items.len() {
                    parsed_syntax.push(self.parse_cached_module(i)?);
                }
            }
        }

        self.diags.sort();
        if (self.syntax_cache.is_none() && self.diags.len() != before) || self.diags.dropped() != 0
        {
            return None;
        }
        if let Some(cache) = self.syntax_cache.as_mut() {
            let paths: HashSet<_> = self
                .items
                .iter()
                .filter_map(|item| {
                    self.sources
                        .get(item.file)
                        .map(mo_base::SourceFile::path_bytes)
                })
                .collect();
            cache
                .files
                .retain(|path, _| paths.contains(path.as_slice()));
        }

        self.assign_canonical_names();
        let ceilings = self.package_ceilings();
        let mut packages = Vec::with_capacity(self.deps.len() + 1);
        packages.push(LoadedPackage {
            name: self.entry_pkg_name,
            version: self.entry_pkg_version,
            prefix: String::from("Main"),
            real_dir: self
                .lock_root
                .clone()
                .or_else(|| self.real_root.clone())
                .unwrap_or_default(),
            src: None,
            allow: None,
            deps: self.entry_dep_records,
        });
        for (index, dep) in self.deps.into_iter().enumerate() {
            packages.push(LoadedPackage {
                name: dep.pkg_name,
                version: dep.pkg_version,
                prefix: dep.canonical_prefix,
                real_dir: dep.real_dir,
                src: (!dep.src_override.is_empty()).then_some(dep.src_override),
                allow: ceilings[index + 1].clone(),
                deps: dep.dep_records,
            });
        }

        let modules = self
            .items
            .into_iter()
            .zip(parsed_syntax)
            .enumerate()
            .map(|(idx, (item, syntax))| {
                let is_black_box_test = self
                    .sources
                    .get(item.file)
                    .is_some_and(|sf| is_black_box_test_path(sf.path_bytes()));
                LoadedModule {
                    id: ModuleId(idx as u32),
                    name: item.name,
                    local_name: item.local_name,
                    file: item.file,
                    library: item.library,
                    is_black_box_test,
                    package: item.pkg,
                    uses: item.uses,
                    syntax,
                }
            })
            .collect();

        Some(ModuleSet {
            root: String::from_utf8_lossy(&self.root).into_owned(),
            root_bytes: self.root,
            modules,
            order,
            manifests: self.manifests,
            packages,
            arena_remaining: self.arena_remaining,
        })
    }
}

#[must_use]
pub fn load_program(
    sources: &mut SourceMap,
    entry: &str,
    options: &LoadOptions,
    diags: &mut DiagBag,
) -> Option<ModuleSet> {
    load_program_bytes(sources, entry.as_bytes(), options, diags)
}

#[must_use]
pub fn load_program_path(
    sources: &mut SourceMap,
    entry: &Path,
    options: &LoadOptions,
    diags: &mut DiagBag,
) -> Option<ModuleSet> {
    let bytes = path_to_bytes(entry);
    load_program_bytes(sources, &bytes, options, diags)
}

#[must_use]
pub fn load_program_bytes(
    sources: &mut SourceMap,
    entry: &[u8],
    options: &LoadOptions,
    diags: &mut DiagBag,
) -> Option<ModuleSet> {
    load_program_overlay(sources, entry, options, &[], diags)
}

#[must_use]
pub fn load_program_bytes_with_black_box(
    sources: &mut SourceMap,
    entry: &[u8],
    options: &LoadOptions,
    diags: &mut DiagBag,
) -> Option<ModuleSet> {
    load_program_inner(
        sources,
        entry,
        options,
        &[],
        diags,
        None,
        None,
        ExtraModules::BlackBox,
    )
}

#[must_use]
pub fn load_program_overlay(
    sources: &mut SourceMap,
    entry: &[u8],
    options: &LoadOptions,
    overlay: &[(Vec<u8>, Vec<u8>)],
    diags: &mut DiagBag,
) -> Option<ModuleSet> {
    load_program_with_manifest_observer(sources, entry, options, overlay, diags, None)
}

#[must_use]
pub fn load_program_with_manifest_observer<'a>(
    sources: &'a mut SourceMap,
    entry: &[u8],
    options: &LoadOptions,
    overlay: &'a [(Vec<u8>, Vec<u8>)],
    diags: &mut DiagBag,
    observer: Option<&'a mut ManifestObserver<'a>>,
) -> Option<ModuleSet> {
    load_program_inner(
        sources,
        entry,
        options,
        overlay,
        diags,
        observer,
        None,
        ExtraModules::None,
    )
}

#[must_use]
pub fn load_program_for_ide(
    sources: &mut SourceMap,
    entry: &[u8],
    options: &LoadOptions,
    overlay: &[(Vec<u8>, Vec<u8>)],
    diags: &mut DiagBag,
    cache: &mut SyntaxCache,
) -> Option<ModuleSet> {
    load_program_inner(
        sources,
        entry,
        options,
        overlay,
        diags,
        None,
        Some(cache),
        ExtraModules::None,
    )
}

enum ExtraModules {
    None,
    BlackBox,
    Migration(Vec<u8>),
}

#[must_use]
pub fn load_program_with_migration(
    sources: &mut SourceMap,
    entry: &[u8],
    options: &LoadOptions,
    migration: Vec<u8>,
    diags: &mut DiagBag,
) -> Option<ModuleSet> {
    load_program_inner(
        sources,
        entry,
        options,
        &[],
        diags,
        None,
        None,
        ExtraModules::Migration(migration),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal program loader accepts sources, entry, options, overlay, diagnostics, manifest observer, cache, and additional modules"
)]
fn load_program_inner<'a>(
    sources: &'a mut SourceMap,
    entry: &[u8],
    options: &LoadOptions,
    overlay: &'a [(Vec<u8>, Vec<u8>)],
    diags: &mut DiagBag,
    observer: Option<&'a mut ManifestObserver<'a>>,
    cache: Option<&'a mut SyntaxCache>,
    extra: ExtraModules,
) -> Option<ModuleSet> {
    let embedded = match &options.library {
        LibraryMode::Embedded { library, .. } => Some(*library),
        LibraryMode::None | LibraryMode::Directory(_) => None,
    };
    let mut loader = Loader::new(
        sources,
        diags,
        embedded,
        false,
        options.upgrade,
        options.syntax_arena_limit,
    );
    loader.overlay = overlay
        .iter()
        .filter_map(|(path, text)| {
            canonicalize_path(&bytes_to_path(path)).map(|path| (path, text.as_slice()))
        })
        .collect();
    loader.observe_manifest = observer;
    loader.syntax_cache = cache;
    let result = load_entry(
        &mut loader,
        entry,
        options,
        matches!(extra, ExtraModules::BlackBox),
    );
    if result && let ExtraModules::Migration(source) = extra {
        let file = match loader.sources.add_bytes(MIGRATION_FILE.as_bytes(), source) {
            Ok(file) => file,
            Err(err) => {
                loader.source_error(err, MIGRATION_FILE.as_bytes(), Span::NONE);
                return None;
            }
        };
        loader.index_module(file, None, Span::NONE, false)?;
    }
    let set = match result {
        true => loader.parse_modules(),
        false => None,
    };
    diags.sort();
    set
}

fn nearest_package(dir: &Path) -> Option<&Path> {
    dir.ancestors().find(|root| {
        !matches!(fs::symlink_metadata(root.join("mo.toml")),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound)
    })
}

#[must_use]
pub fn project_entry(dir: &Path, diags: &mut DiagBag) -> Option<Vec<u8>> {
    let root = nearest_package(dir)?;
    let path = path_to_bytes(&root.join("mo.toml"));
    let mut sources = SourceMap::new();
    let mut loader = Loader::new(&mut sources, diags, None, false, false, 0);
    let raw = loader.read_manifest_bytes(&path)?;
    let entry = loader.parse_manifest_bytes(&path, &raw)?.entry?;
    let target = root.join(entry);
    let resolved = fs::canonicalize(&target).unwrap_or_else(|_| target.clone());
    if !resolved.starts_with(root) {
        loader.manifest_error(&path, "package entry resolves outside the package", None);
        return None;
    }
    if nearest_package(target.parent()?) != Some(root)
        || (target != resolved && nearest_package(resolved.parent()?) != Some(root))
    {
        loader.manifest_error(
            &path,
            "package entry crosses into a nested package",
            Some("Choose an entry owned by this mo.toml or run inside the nested package."),
        );
        return None;
    }
    Some(path_to_bytes(&target))
}

#[must_use]
pub fn collect_mvs_snapshot(
    folder: &Path,
    lock: &[LockEntry],
    staged_vendor: Option<&Path>,
    diags: &mut DiagBag,
) -> Option<MvsSnapshot> {
    let mut sources = SourceMap::new();
    let mut loader = Loader::new(&mut sources, diags, None, false, false, 0);
    loader.real_root = Some(canonicalize_path(folder)?);
    loader.collect_git = true;
    loader.lock = Some(lock.to_vec());
    loader.staged_vendor = staged_vendor.map(Path::to_path_buf);
    if !loader.discover_and_load_manifest() {
        return None;
    }
    let lock_root = loader
        .lock_root
        .as_deref()
        .map(|root| bytes_to_path(root).into_owned());
    Some(MvsSnapshot {
        lock_root,
        requirements: loader.git_deps,
        incompatible_git: loader.incompatible_git,
    })
}

fn load_entry(
    loader: &mut Loader<'_, '_>,
    raw_entry: &[u8],
    options: &LoadOptions,
    discover_black_box: bool,
) -> bool {
    let Some(entry) = loader.normal_path(raw_entry) else {
        return false;
    };
    let mut disk_library: Option<Vec<u8>> = None;

    match &options.library {
        LibraryMode::Directory(lib_path) => {
            let lib_bytes = path_to_bytes(lib_path);
            let Some(norm_lib) = loader.normal_path(&lib_bytes) else {
                return false;
            };
            let Some(real_lib) = loader.real_path(&norm_lib, Span::NONE, true) else {
                return false;
            };
            if let Some(resolved) = canonicalize_path(&bytes_to_path(&entry))
                && is_strictly_under_root(&real_lib, &resolved)
            {
                let Some(real_entry) = loader.real_path(&entry, Span::NONE, false) else {
                    return false;
                };
                loader.real_entry = Some(real_entry);
            }
            loader.real_library = Some(real_lib);
            disk_library = Some(norm_lib);
        }
        LibraryMode::Embedded {
            entry_root: Some(entry_root),
            ..
        } => {
            if let Some(lib_resolved) = canonicalize_path(entry_root)
                && let Some(entry_resolved) = canonicalize_path(&bytes_to_path(&entry))
                && is_strictly_under_root(&lib_resolved, &entry_resolved)
            {
                let Some(real_entry) = loader.real_path(&entry, Span::NONE, false) else {
                    return false;
                };
                let mut rel_bytes = &real_entry[lib_resolved.len()..];
                while let Some(rest) = rel_bytes.strip_prefix(b"/") {
                    rel_bytes = rest;
                }
                let rel = String::from_utf8_lossy(rel_bytes).into_owned();
                loader.real_entry = Some(real_entry);
                loader.entry_library_rel = Some(rel);
            }
        }
        LibraryMode::Embedded {
            entry_root: None, ..
        }
        | LibraryMode::None => {}
    }

    let entry_is_lib = loader.real_entry.is_some();
    if loader
        .read_module(&entry, None, Span::NONE, entry_is_lib)
        .is_none()
    {
        return false;
    }

    let (entry_path_span, relative) = {
        let item = &loader.items[0];
        let tree = &item.header.tree;
        let pnode = item.header.header.path;
        let span = tree.node(pnode).span;
        let rel = extract_path_text(tree, pnode, true);
        (span, rel)
    };
    let Some(relative) = relative else {
        loader.report(
            ErrorCode::PathTooLong,
            entry_path_span,
            "a module's path is too long",
            None,
            None,
        );
        return false;
    };

    let a = entry.len();
    let b = relative.len();
    if !entry_matches_module_path(&entry, relative.as_bytes()) {
        loader.report(
            ErrorCode::ModuleName,
            entry_path_span,
            "the module's name doesn't match its file",
            Some(
                "Each part of a module's name becomes a lowercase folder or file name \
                 with hyphens between words (reference 2.1).",
            ),
            Some(&relative),
        );
        return false;
    }

    let root = entry[..a - b].to_vec();
    let Some(real_root) = loader.real_path(&root, entry_path_span, false) else {
        return false;
    };
    loader.root = root;
    loader.real_root = Some(real_root);

    if !loader.discover_and_load_manifest() {
        return false;
    }

    if options.upgrade {
        let placeholder = b"module UpgradeOld\n";
        let file = match loader
            .sources
            .add_bytes(b"<UpgradeOld>".to_vec(), placeholder.to_vec())
        {
            Ok(id) => id,
            Err(err) => {
                loader.source_error(err, b"<UpgradeOld>", Span::NONE);
                return false;
            }
        };
        if loader
            .index_module(file, Some("UpgradeOld"), Span::NONE, false)
            .is_none()
        {
            return false;
        }
    }

    if let Some(lib_dir) = disk_library {
        if !loader.library_files(&lib_dir) {
            return false;
        }
    } else if let Some(embedded) = loader.embedded
        && !loader.embedded_library_files(embedded)
    {
        return false;
    }

    if discover_black_box && !entry_is_lib && !is_black_box_test_path(&entry) {
        let mut scan_dirs: Vec<PathBuf> = Vec::new();
        let entry_path = bytes_to_path(&entry);
        let entry_dir = entry_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        scan_dirs.push(entry_dir);
        for item in &loader.items {
            if item.library || item.pkg.is_some() {
                continue;
            }
            if let Some(sf) = loader.sources.get(item.file) {
                let p = bytes_to_path(sf.path_bytes());
                if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty())
                    && !scan_dirs.iter().any(|d| d == parent)
                {
                    scan_dirs.push(parent.to_path_buf());
                }
            }
        }
        let mut test_files: Vec<PathBuf> = Vec::new();
        for dir in &scan_dirs {
            if let Ok(entries) = fs::read_dir(dir) {
                for dent in entries.flatten() {
                    let path = dent.path();
                    let is_file = dent.file_type().is_ok_and(|ft| ft.is_file());
                    let is_bb = is_black_box_test_path(&path_to_bytes(&path));
                    if is_file && is_bb && !test_files.contains(&path) {
                        test_files.push(path);
                    }
                }
            }
        }
        test_files.sort();
        for path in test_files {
            let raw = path_to_bytes(&path);
            let Some(norm) = loader.normal_path(&raw) else {
                return false;
            };
            let Some(id) = loader.read_module(&norm, None, Span::NONE, false) else {
                return false;
            };
            let (span, rel) = {
                let item = &loader.items[id];
                let tree = &item.header.tree;
                let pnode = item.header.header.path;
                (tree.node(pnode).span, extract_path_text(tree, pnode, true))
            };
            let Some(rel_str) = rel else {
                loader.report(
                    ErrorCode::PathTooLong,
                    span,
                    "a module's path is too long",
                    None,
                    None,
                );
                return false;
            };
            let rel_from_root = norm
                .strip_prefix(loader.root.as_slice())
                .unwrap_or(norm.as_slice());
            let matches_root = rel_from_root.len() == rel_str.len()
                && entry_matches_module_path(rel_from_root, rel_str.as_bytes());
            if !matches_root {
                loader.report(
                    ErrorCode::ModuleName,
                    span,
                    "the module's name doesn't match its file",
                    Some("A black-box test file `foo_test.mo` declares `module FooTest` matching its path under the program root."),
                    Some(&rel_str),
                );
                return false;
            }
        }
    }

    true
}

#[cfg(test)]
pub(crate) fn load_bundle_with_library_entry_limit(
    sources: &mut SourceMap,
    options: &LoadOptions,
    library_entries_limit: u64,
    diags: &mut DiagBag,
) -> Option<ModuleSet> {
    let count = sources.len();
    if count == 0 || u64::from(count) > MO_LIMIT_FILES {
        return None;
    }
    let mut loader = Loader::new(
        sources,
        diags,
        None,
        false,
        options.upgrade,
        options.syntax_arena_limit,
    );
    loader.library_entries_limit = library_entries_limit;
    for i in 0..count {
        loader.index_module(i, None, Span::NONE, false)?;
    }
    if let LibraryMode::Directory(lib_path) = &options.library {
        let lib_bytes = path_to_bytes(lib_path);
        let norm_lib = loader.normal_path(&lib_bytes)?;
        let real_lib = loader.real_path(&norm_lib, Span::NONE, true)?;
        loader.real_library = Some(real_lib);
        if !loader.library_files(&norm_lib) {
            return None;
        }
    }
    loader.memory_only = true;
    let set = loader.parse_modules();
    diags.sort();
    set
}

pub const MIGRATION_FILE: &str = ".mo/migration.mo";

#[must_use]
pub fn load_bundle_with_library(
    sources: &mut SourceMap,
    options: &LoadOptions,
    diags: &mut DiagBag,
) -> Option<ModuleSet> {
    load_bundle_with_template(sources, None, options, diags)
}

#[must_use]
pub fn load_bundle_with_template(
    sources: &mut SourceMap,
    template: Option<&ModuleSet>,
    options: &LoadOptions,
    diags: &mut DiagBag,
) -> Option<ModuleSet> {
    let count = sources.len();
    if count == 0 || u64::from(count) > MO_LIMIT_FILES {
        return None;
    }
    if sources.get(0).is_some_and(|s| {
        let path = s
            .path_bytes()
            .rsplit(|&b| b == b'/')
            .next()
            .unwrap_or_default();
        matches!(path, b"mo.lock" | b"mo.toml" | b".mo-keep")
    }) {
        let _ = diags.push(Diagnostic::new(
            ErrorCode::UpgradeBundleFormat,
            Span::NONE,
            "source bundle entry must be a module, not package metadata",
        ));
        return None;
    }
    let has_manifest = (0..count).any(|i| {
        sources
            .get(i)
            .is_some_and(|s| s.path_bytes() == b"mo.toml" || s.path_bytes().ends_with(b"/mo.toml"))
    });
    let embedded = match &options.library {
        LibraryMode::Embedded { library, .. } => Some(*library),
        LibraryMode::None | LibraryMode::Directory(_) => None,
    };
    let mut loader = Loader::new(
        sources,
        diags,
        embedded,
        false,
        options.upgrade,
        options.syntax_arena_limit,
    );
    let mut ok = true;

    if has_manifest {
        for i in 0..count {
            let Some(path) = loader.sources.get(i).map(|f| f.path_bytes().to_vec()) else {
                ok = false;
                break;
            };
            let Some(norm) = loader.normal_path(&path) else {
                ok = false;
                break;
            };
            loader.virtual_files.insert(norm, i);
        }
        loader.virtual_bundle = true;
        if ok {
            let Some(entry_path) = loader
                .sources
                .get(0)
                .map(|f| f.path_bytes().to_vec())
                .and_then(|p| loader.normal_path(&p))
            else {
                diags.sort();
                return None;
            };
            if loader
                .index_module_pkg(0, None, Span::NONE, false, Some(0))
                .is_some()
            {
                let (entry_path_span, relative) = {
                    let item = &loader.items[0];
                    let tree = &item.header.tree;
                    let pnode = item.header.header.path;
                    (tree.node(pnode).span, extract_path_text(tree, pnode, true))
                };
                if let Some(relative) = relative {
                    let a = entry_path.len();
                    let b = relative.len();
                    if !entry_matches_module_path(&entry_path, relative.as_bytes()) {
                        loader.report(
                            ErrorCode::ModuleName,
                            entry_path_span,
                            "the module's name doesn't match its file",
                            Some(
                                "Each part of a module's name becomes a lowercase folder or file name \
                                 with hyphens between words (reference 2.1).",
                            ),
                            Some(&relative),
                        );
                        ok = false;
                    } else {
                        let root = entry_path[..a - b].to_vec();
                        let real_dir = root.strip_suffix(b"/").unwrap_or(&root).to_vec();
                        loader.root = root;
                        loader.real_root = Some(real_dir);
                        if !loader.discover_and_load_manifest() {
                            ok = false;
                        }
                    }
                } else {
                    loader.report(
                        ErrorCode::PathTooLong,
                        entry_path_span,
                        "a module's path is too long",
                        None,
                        None,
                    );
                    ok = false;
                }
            } else {
                ok = false;
            }
            if ok {
                for i in 1..count {
                    let extra_root = loader.sources.get(i).is_some_and(|s| {
                        s.path_bytes() == MIGRATION_FILE.as_bytes()
                            || s.path_bytes() == b"UpgradeOld"
                            || s.path_bytes().starts_with(b"UpgradeOld.")
                    });
                    if extra_root
                        && loader
                            .index_module_pkg(i, None, Span::NONE, false, Some(0))
                            .is_none()
                    {
                        ok = false;
                        break;
                    }
                }
            }
            if ok && options.upgrade && loader.find_in_pkg(Some(0), "UpgradeOld").is_none() {
                let placeholder = b"module UpgradeOld\n";
                match loader
                    .sources
                    .add_bytes(b"<UpgradeOld>".to_vec(), placeholder.to_vec())
                {
                    Ok(file) => {
                        if loader
                            .index_module_pkg(file, Some("UpgradeOld"), Span::NONE, false, Some(0))
                            .is_none()
                        {
                            ok = false;
                        }
                    }
                    Err(err) => {
                        loader.source_error(err, b"<UpgradeOld>", Span::NONE);
                        ok = false;
                    }
                }
            }
        }
    } else if let Some(tmpl) = template.filter(|t| !t.packages.is_empty()) {
        loader.populate_from_template(tmpl);
        let nonlib_pkgs: Vec<Option<usize>> = tmpl
            .modules
            .iter()
            .filter(|m| !m.library)
            .map(|m| m.package)
            .collect();
        for i in 0..count {
            let pkg = nonlib_pkgs.get(i as usize).copied().flatten().or(Some(0));
            if loader
                .index_module_pkg(i, None, Span::NONE, false, pkg)
                .is_none()
            {
                ok = false;
                break;
            }
        }
    } else {
        for i in 0..count {
            if loader.sources.get(i).is_some_and(|s| {
                s.path_bytes() == b"mo.lock" || s.path_bytes().ends_with(b"/mo.lock")
            }) {
                continue;
            }
            if loader.index_module(i, None, Span::NONE, false).is_none() {
                ok = false;
                break;
            }
        }
    }

    if ok {
        match &options.library {
            LibraryMode::Directory(lib_path) => {
                let lib_bytes = path_to_bytes(lib_path);
                if let Some(norm_lib) = loader.normal_path(&lib_bytes)
                    && let Some(real_lib) = loader.real_path(&norm_lib, Span::NONE, true)
                {
                    loader.real_library = Some(real_lib);
                    if !loader.library_files(&norm_lib) {
                        ok = false;
                    }
                } else {
                    ok = false;
                }
            }
            LibraryMode::Embedded { library, .. } => {
                if !loader.embedded_library_files(library) {
                    ok = false;
                }
            }
            LibraryMode::None => {}
        }
    }
    loader.memory_only = true;
    let set = if ok { loader.parse_modules() } else { None };
    diags.sort();
    set
}

#[must_use]
pub fn load_program_sources(
    sources: &mut SourceMap,
    library_flags: Option<&[bool]>,
    diags: &mut DiagBag,
) -> Option<ModuleSet> {
    load_program_sources_impl(sources, None, library_flags, diags)
}

#[must_use]
pub fn load_program_sources_preserving_packages(
    sources: &mut SourceMap,
    template: &ModuleSet,
    library_flags: Option<&[bool]>,
    diags: &mut DiagBag,
) -> Option<ModuleSet> {
    load_program_sources_impl(sources, Some(template), library_flags, diags)
}

fn load_program_sources_impl(
    sources: &mut SourceMap,
    template: Option<&ModuleSet>,
    library_flags: Option<&[bool]>,
    diags: &mut DiagBag,
) -> Option<ModuleSet> {
    let count = sources.len();
    if count == 0 || u64::from(count) > MO_LIMIT_FILES {
        return None;
    }
    let mut loader = Loader::new(
        sources,
        diags,
        None,
        true,
        false,
        MO_CLI_CHECK_SIZE as usize,
    );
    if let Some(tmpl) = template.filter(|t| !t.packages.is_empty()) {
        loader.populate_from_template(tmpl);
    }
    let mut ok = true;
    for i in 0..count {
        let is_lib = library_flags
            .and_then(|flags| flags.get(i as usize).copied())
            .unwrap_or(false);
        let pkg = if is_lib {
            None
        } else if let Some(tmpl) = template.filter(|t| !t.packages.is_empty()) {
            tmpl.modules
                .get(i as usize)
                .and_then(|m| m.package)
                .or(Some(0))
        } else {
            Some(0)
        };
        if loader
            .index_module_pkg(i, None, Span::NONE, is_lib, pkg)
            .is_none()
        {
            ok = false;
            break;
        }
    }
    let set = if ok { loader.parse_modules() } else { None };
    diags.sort();
    set
}

fn syntax_mentions_network(tree: &SyntaxTree) -> bool {
    for idx in 0..tree.node_count() {
        let nid = NodeId(idx as u32);
        let node = tree.node(nid);
        if node.kind == SyntaxKind::CapName && tree.node_text(nid) == Some(b"Network") {
            return true;
        }
    }
    false
}

fn syntax_mentions_sqlite(tree: &SyntaxTree) -> bool {
    for idx in 0..tree.node_count() {
        let nid = NodeId(idx as u32);
        let node = tree.node(nid);
        if node.kind == SyntaxKind::CapName
            && let Some(text) = tree.node_text(nid)
            && matches!(
                text,
                b"Sqlite"
                    | b"QueryStats"
                    | b"SqliteDecodeError"
                    | b"MissingColumn"
                    | b"TypeMismatch"
                    | b"InvalidValue"
                    | b"ExpectedOneRow"
            )
        {
            return true;
        }
    }
    false
}

fn extract_path_text(tree: &SyntaxTree, path_node: NodeId, filename: bool) -> Option<String> {
    let limit = MO_LIMIT_PATH_SIZE as usize;
    let node = tree.node(path_node);
    let mut dotted = String::new();
    for (i, child) in node.children.iter().enumerate() {
        let cid = (*child)?;
        let part = tree.node_text(cid)?;
        if part.len() > limit.saturating_sub(dotted.len()) {
            return None;
        }
        if let Ok(s) = std::str::from_utf8(part) {
            dotted.push_str(s);
        } else {
            dotted.push_str(&String::from_utf8_lossy(part));
        }
        if i + 1 < node.children.len() {
            if dotted.len() == limit {
                return None;
            }
            dotted.push('.');
        }
    }
    if filename {
        module_path(dotted.as_bytes())
            .ok()
            .map(|mp| mp.into_string())
    } else {
        Some(dotted)
    }
}

fn bytes_to_path(bytes: &[u8]) -> Cow<'_, Path> {
    #[cfg(unix)]
    {
        Cow::Borrowed(Path::new(OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        Cow::Owned(PathBuf::from(String::from_utf8_lossy(bytes).into_owned()))
    }
}

fn path_to_bytes(path: &Path) -> Vec<u8> {
    os_str_to_bytes(path.as_os_str())
}

fn os_str_to_bytes(s: &OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        s.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        s.to_string_lossy().into_owned().into_bytes()
    }
}

fn canonicalize_path(path: &Path) -> Option<Vec<u8>> {
    let resolved = fs::canonicalize(path).ok()?;
    let bytes = path_to_bytes(&resolved);
    if (bytes.len() as u64) > MO_LIMIT_PATH_SIZE {
        None
    } else {
        Some(bytes)
    }
}

fn shown_from_cwd(real_dir: &[u8]) -> Vec<u8> {
    std::env::current_dir()
        .ok()
        .and_then(|cwd| canonicalize_path(&cwd))
        .filter(|cwd| is_strictly_under_root(cwd, real_dir))
        .map_or_else(
            || real_dir.to_vec(),
            |cwd| real_dir[cwd.len() + 1..].to_vec(),
        )
}

fn is_strictly_under_root(root: &[u8], candidate: &[u8]) -> bool {
    let n = root.len();
    candidate.starts_with(root) && (n == 1 || candidate.get(n) == Some(&b'/'))
}

fn is_under_or_equal(root: &[u8], candidate: &[u8]) -> bool {
    let n = root.len();
    candidate.starts_with(root)
        && (n == 1 || candidate.len() == n || candidate.get(n) == Some(&b'/'))
}

fn is_under_root_lex(root: &[u8], candidate: &[u8], strict: bool) -> bool {
    let r = if root.len() > 1 {
        root.strip_suffix(b"/").unwrap_or(root)
    } else {
        root
    };
    if r.is_empty() {
        return if strict { !candidate.is_empty() } else { true };
    }
    if r == b"/" {
        return if strict {
            candidate.len() > 1 && candidate.starts_with(b"/")
        } else {
            candidate.starts_with(b"/")
        };
    }
    let n = r.len();
    if strict {
        candidate.len() > n && candidate.starts_with(r) && candidate.get(n) == Some(&b'/')
    } else {
        candidate.starts_with(r) && (candidate.len() == n || candidate.get(n) == Some(&b'/'))
    }
}

fn join_lexical_path(base_dir: &[u8], rel: &[u8]) -> Option<Vec<u8>> {
    let is_abs = rel.starts_with(b"/") || base_dir.starts_with(b"/");
    let mut segs: Vec<&[u8]> = Vec::new();
    if !rel.starts_with(b"/") {
        for seg in base_dir.split(|&b| b == b'/') {
            if seg.is_empty() || seg == b"." {
                continue;
            }
            if seg == b".." {
                if segs.pop().is_none() && !is_abs {
                    return None;
                }
            } else {
                segs.push(seg);
            }
        }
    }
    for seg in rel.split(|&b| b == b'/') {
        if seg.is_empty() || seg == b"." {
            continue;
        }
        if seg == b".." {
            if segs.pop().is_none() && !is_abs {
                return None;
            }
        } else {
            segs.push(seg);
        }
    }
    let mut out = Vec::new();
    if is_abs {
        out.push(b'/');
    }
    for (i, seg) in segs.iter().enumerate() {
        if i > 0 {
            out.push(b'/');
        }
        if out.len() + seg.len() > MO_LIMIT_PATH_SIZE as usize {
            return None;
        }
        out.extend_from_slice(seg);
    }
    if (out.len() as u64) > MO_LIMIT_PATH_SIZE {
        None
    } else {
        Some(out)
    }
}

pub(crate) enum ManifestOpenError {
    NotRegular,
    Unreadable,
}

#[cfg(unix)]
pub(crate) fn open_regular_nonblocking(path: &Path) -> Result<fs::File, ManifestOpenError> {
    let fd = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    )
    .map_err(|_| ManifestOpenError::Unreadable)?;
    let file = fs::File::from(fd);
    let meta = file.metadata().map_err(|_| ManifestOpenError::Unreadable)?;
    if !meta.is_file() {
        return Err(ManifestOpenError::NotRegular);
    }
    Ok(file)
}

#[cfg(not(unix))]
pub(crate) fn open_regular_nonblocking(path: &Path) -> Result<fs::File, ManifestOpenError> {
    let meta = fs::metadata(path).map_err(|_| ManifestOpenError::Unreadable)?;
    if !meta.is_file() {
        return Err(ManifestOpenError::NotRegular);
    }
    fs::File::open(path).map_err(|_| ManifestOpenError::Unreadable)
}

#[cfg(unix)]
pub fn read_regular_file_into_sources(
    sources: &mut SourceMap,
    path_bytes: &[u8],
) -> Result<u32, SourceError> {
    if u64::from(sources.len()) >= MO_LIMIT_FILES {
        return Err(SourceError::TooManyFiles);
    }
    if (path_bytes.len() as u64) > MO_LIMIT_PATH_SIZE {
        return Err(SourceError::PathTooLong);
    }
    let fd = rustix::fs::open(
        bytes_to_path(path_bytes).as_ref(),
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    )
    .map_err(|e| SourceError::Unreadable(e.to_string()))?;
    let file = fs::File::from(fd);
    let meta = file
        .metadata()
        .map_err(|e| SourceError::Unreadable(e.to_string()))?;
    if !meta.is_file() {
        return Err(SourceError::Unreadable("not a regular file".to_string()));
    }
    let mut buf = Vec::new();
    let mut reader = file.take(MO_LIMIT_FILE_SIZE + 1);
    reader
        .read_to_end(&mut buf)
        .map_err(|e| SourceError::Unreadable(e.to_string()))?;
    if (buf.len() as u64) > MO_LIMIT_FILE_SIZE {
        return Err(SourceError::FileTooBig);
    }
    sources.add_bytes(path_bytes.to_vec(), buf)
}

#[cfg(not(unix))]
pub fn read_regular_file_into_sources(
    sources: &mut SourceMap,
    path_bytes: &[u8],
) -> Result<u32, SourceError> {
    sources.add_file(&bytes_to_path(path_bytes))
}

fn toml_skip_ws(s: &[u8], pos: &mut usize) {
    while *pos < s.len() && (s[*pos] == b' ' || s[*pos] == b'\t') {
        *pos += 1;
    }
}

fn toml_is_bare_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

fn toml_parse_bare_key<'a>(s: &'a str, pos: &mut usize) -> Option<&'a str> {
    let bytes = s.as_bytes();
    let start = *pos;
    while *pos < bytes.len() && toml_is_bare_char(bytes[*pos]) {
        *pos += 1;
    }
    if *pos == start {
        None
    } else {
        Some(&s[start..*pos])
    }
}

fn toml_parse_string_array(s: &str, pos: &mut usize) -> Option<Vec<String>> {
    let bytes = s.as_bytes();
    if bytes.get(*pos) != Some(&b'[') {
        return None;
    }
    *pos += 1;
    let mut out = Vec::new();
    loop {
        toml_skip_ws(bytes, pos);
        if bytes.get(*pos) == Some(&b']') {
            *pos += 1;
            return Some(out);
        }
        if !out.is_empty() {
            if bytes.get(*pos) != Some(&b',') {
                return None;
            }
            *pos += 1;
            toml_skip_ws(bytes, pos);
        }
        out.push(toml_parse_string(s, pos)?);
    }
}

fn toml_parse_string(s: &str, pos: &mut usize) -> Option<String> {
    let bytes = s.as_bytes();
    if *pos >= bytes.len() || bytes[*pos] != b'"' {
        return None;
    }
    *pos += 1;
    let mut out = Vec::with_capacity(bytes.len().saturating_sub(*pos));
    while *pos < bytes.len() {
        let c = bytes[*pos];
        *pos += 1;
        if c == b'"' {
            return String::from_utf8(out).ok();
        }
        if c < 0x20 || c == 0x7f {
            return None;
        }
        if c == b'\\' {
            if *pos >= bytes.len() {
                return None;
            }
            let esc = bytes[*pos];
            *pos += 1;
            match esc {
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                _ => return None,
            }
        } else {
            out.push(c);
        }
    }
    None
}
