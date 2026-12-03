use std::fmt;
use std::fmt::Write as _;
use std::fs;
use std::io::Read as _;
use std::path::{Component, Path};

use mo_def::limits::{
    MO_LIMIT_DEPENDENCIES, MO_LIMIT_LOCK_SIZE, MO_LIMIT_PACKAGE_FILES, MO_LIMIT_PACKAGE_SIZE,
};
use sha2::{Digest, Sha256};

/// Strict `MAJOR.MINOR.PATCH` semantic version used by MVS resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl SemVer {
    /// Parses a strict `X.Y.Z` semantic version without leading `v` or pre-release tags.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let mut parts = raw.split('.');
        let major_s = parts.next()?;
        let minor_s = parts.next()?;
        let patch_s = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major: parse_semver_part(major_s)?,
            minor: parse_semver_part(minor_s)?,
            patch: parse_semver_part(patch_s)?,
        })
    }

    /// Compatibility stream key: `(0, Some(minor))` pre-1.0 and `(major, None)` for `>= 1.0`.
    #[must_use]
    pub const fn stream_key(self) -> (u64, Option<u64>) {
        if self.major == 0 {
            (0, Some(self.minor))
        } else {
            (self.major, None)
        }
    }

    /// Returns whether two versions belong to the same SemVer compatibility stream.
    #[must_use]
    pub fn compatible_with(self, other: Self) -> bool {
        self.stream_key() == other.stream_key()
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

fn parse_semver_part(part: &str) -> Option<u64> {
    if part.is_empty() || (part.len() > 1 && part.starts_with('0')) {
        return None;
    }
    if !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse().ok()
}

/// How a git dependency in `mo.toml` selects its source revision.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GitSelector {
    Rev(String),
    Version(SemVer),
}

impl GitSelector {
    #[must_use]
    pub fn folder_key(&self) -> String {
        match self {
            Self::Rev(r) => r.clone(),
            Self::Version(v) => format!("v:{v}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitDependency {
    pub git: String,
    pub subdir: Option<String>,
    pub selector: GitSelector,
    pub fetched: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockEntry {
    pub folder: String,
    pub git: String,
    pub subdir: Option<String>,
    pub selector: GitSelector,
    pub commit: String,
    pub sha256: String,
}

pub const VENDOR_FOLDER: &str = ".mo/deps";
pub const LOCK_FILE: &str = "mo.lock";

/// Finds the lock row that satisfies a manifest's selector.
pub fn select_lock<'a>(
    lock: &'a [LockEntry],
    git: &str,
    subdir: Option<&str>,
    selector: &GitSelector,
) -> Option<&'a LockEntry> {
    let matches = lock
        .iter()
        .filter(|entry| entry.git == git && entry.subdir.as_deref() == subdir);
    match selector {
        GitSelector::Rev(_) => matches
            .into_iter()
            .find(|entry| &entry.selector == selector),
        GitSelector::Version(required) => matches
            .filter_map(|entry| match entry.selector {
                GitSelector::Version(ver) if ver.compatible_with(*required) && ver >= *required => {
                    Some((ver, entry))
                }
                _ => None,
            })
            .max_by_key(|(ver, _)| *ver)
            .map(|(_, entry)| entry),
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Normalizes a `mo.toml` dependency key to canonical lowercase kebab-case (`lib_pkg` -> `lib-pkg`).
#[must_use]
pub fn normalize_dep_key(key: &str) -> String {
    key.replace('_', "-").to_ascii_lowercase()
}

/// Converts a kebab-case / snake_case package or dependency name into a valid `CapCase` prefix
/// (`arvo` -> `Arvo`, `pkg-a` -> `PkgA`, `lib_pkg` -> `LibPkg`).
#[must_use]
pub fn kebab_to_cap_case(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for seg in raw.split(|c: char| !c.is_ascii_alphanumeric()) {
        if seg.is_empty() {
            continue;
        }
        let mut chars = seg.chars();
        if let Some(first) = chars.next() {
            if out.is_empty() && !first.is_ascii_alphabetic() {
                out.push('P');
            }
            out.push(first.to_ascii_uppercase());
            for ch in chars {
                out.push(ch);
            }
        }
    }
    if out.is_empty() {
        out.push_str("Pkg");
    }
    out
}

pub fn git_url_allowed(url: &str) -> bool {
    ["https://", "ssh://", "file://"]
        .iter()
        .any(|scheme| url.len() > scheme.len() && url.starts_with(scheme))
        && url
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\'))
}

pub fn git_rev_allowed(rev: &str) -> bool {
    !rev.is_empty()
        && !rev.starts_with('-')
        && rev
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
}

/// Validates an optional `subdir` relative path within a git repository.
#[must_use]
pub fn git_subdir_allowed(subdir: &str) -> bool {
    !subdir.is_empty()
        && !subdir.starts_with('/')
        && !subdir.ends_with('/')
        && !subdir.starts_with('-')
        && subdir
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\'))
        && subdir.split('/').all(|seg| {
            !seg.contains(':')
                && matches!(
                    Path::new(seg).components().next(),
                    Some(Component::Normal(_))
                )
        })
}

/// Returns candidate git tag names in resolution priority order for `(subdir, ver)`.
#[must_use]
pub fn subdir_rel_tags(subdir: Option<&str>, ver: SemVer) -> Vec<String> {
    let mut tags = Vec::with_capacity(4);
    if let Some(sub) = subdir {
        tags.push(format!("{sub}/v{ver}"));
        tags.push(format!("{sub}/{ver}"));
    }
    tags.push(format!("v{ver}"));
    tags.push(ver.to_string());
    tags
}

pub fn vendor_folder(git: &str, subdir: Option<&str>, selector_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(git.as_bytes());
    hasher.update([0]);
    hasher.update(subdir.unwrap_or("").as_bytes());
    hasher.update([0]);
    hasher.update(selector_key.as_bytes());
    let stem = subdir
        .and_then(|s| s.rsplit('/').next())
        .unwrap_or_else(|| {
            let s = git.trim_end_matches('/').rsplit('/').next().unwrap_or("");
            s.strip_suffix(".git").unwrap_or(s)
        });
    let name: String = stem
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(32)
        .collect();
    let prefix = if name.is_empty() { "dep" } else { &name };
    format!("{prefix}-{}", &hex(&hasher.finalize())[..16])
}

fn legacy_vendor_folder(git: &str, rev: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(git.as_bytes());
    hasher.update([0]);
    hasher.update(rev.as_bytes());
    let stem = git.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let stem: String = stem
        .strip_suffix(".git")
        .unwrap_or(stem)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(32)
        .collect();
    format!("{stem}-{}", &hex(&hasher.finalize())[..12])
}

fn hash_folder(dir: &Path, relative: &str, hasher: &mut Sha256, budget: &mut (u64, u64)) -> bool {
    let Ok(read) = fs::read_dir(dir) else {
        return false;
    };
    let mut names = Vec::new();
    for entry in read {
        let Ok(entry) = entry else {
            return false;
        };
        let Ok(name) = entry.file_name().into_string() else {
            return false;
        };
        names.push(name);
    }
    names.sort();
    for name in names {
        let path = dir.join(&name);
        let shown = format!("{relative}{name}");
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return false;
        };
        if meta.is_dir() {
            if !hash_folder(&path, &format!("{shown}/"), hasher, budget) {
                return false;
            }
        } else if meta.is_file() {
            if budget.0 == 0 || meta.len() > budget.1 {
                return false;
            }
            let Ok(bytes) = fs::read(&path) else {
                return false;
            };
            if bytes.len() as u64 > budget.1 {
                return false;
            }
            budget.0 -= 1;
            budget.1 -= bytes.len() as u64;
            hasher.update((shown.len() as u64).to_le_bytes());
            hasher.update(shown.as_bytes());
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(&bytes);
        } else {
            return false;
        }
    }
    true
}

pub fn tree_sha256(dir: &Path) -> Option<String> {
    if !fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return None;
    }
    let mut hasher = Sha256::new();
    let mut budget = (MO_LIMIT_PACKAGE_FILES, MO_LIMIT_PACKAGE_SIZE);
    hash_folder(dir, "", &mut hasher, &mut budget).then(|| hex(&hasher.finalize()))
}

fn parse_lock_table(table: &str) -> Option<Vec<(String, String)>> {
    let bytes = table.as_bytes();
    let mut pos = 0usize;
    let mut out = Vec::new();
    let skip_ws = |p: &mut usize| {
        while *p < bytes.len() && (bytes[*p] == b' ' || bytes[*p] == b'\t') {
            *p += 1;
        }
    };
    skip_ws(&mut pos);
    if bytes.get(pos) == Some(&b'}') {
        return Some(out);
    }
    loop {
        skip_ws(&mut pos);
        let k_start = pos;
        while pos < bytes.len()
            && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_' || bytes[pos] == b'-')
        {
            pos += 1;
        }
        if pos == k_start {
            return None;
        }
        let key = table[k_start..pos].to_string();
        skip_ws(&mut pos);
        if bytes.get(pos) != Some(&b'=') {
            return None;
        }
        pos += 1;
        skip_ws(&mut pos);
        if bytes.get(pos) != Some(&b'"') {
            return None;
        }
        pos += 1;
        let v_start = pos;
        while pos < bytes.len() && bytes[pos] != b'"' {
            if bytes[pos] == b'\\' {
                return None;
            }
            pos += 1;
        }
        if bytes.get(pos) != Some(&b'"') {
            return None;
        }
        let val = table[v_start..pos].to_string();
        pos += 1;
        out.push((key, val));
        skip_ws(&mut pos);
        if bytes.get(pos) == Some(&b'}') {
            pos += 1;
            skip_ws(&mut pos);
            return (pos == bytes.len()).then_some(out);
        }
        if bytes.get(pos) != Some(&b',') {
            return None;
        }
        pos += 1;
    }
}

/// Parses `mo.lock` content from a UTF-8 string.
#[must_use]
pub fn read_lock_str(text: &str) -> Option<Vec<LockEntry>> {
    if text.len() as u64 > MO_LIMIT_LOCK_SIZE {
        return None;
    }
    let mut entries = Vec::new();
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') || line == "[packages]" {
            continue;
        }
        let (folder, table) = line.split_once(" = { ")?;
        let pairs = parse_lock_table(table)?;
        let get = |k: &str| {
            pairs
                .iter()
                .find(|(pk, _)| pk == k)
                .map(|(_, v)| v.as_str())
        };
        let git = get("git")?.to_string();
        if !git_url_allowed(&git)
            || entries.len() as u64 >= MO_LIMIT_DEPENDENCIES
            || entries.iter().any(|e: &LockEntry| e.folder == folder)
        {
            return None;
        }
        let subdir = get("subdir").map(ToOwned::to_owned);
        if let Some(ref sub) = subdir
            && !git_subdir_allowed(sub)
        {
            return None;
        }
        let selector = match (get("version"), get("rev")) {
            (Some(ver), None) => GitSelector::Version(SemVer::parse(ver)?),
            (None, Some(rev)) if git_rev_allowed(rev) => GitSelector::Rev(rev.to_string()),
            _ => return None,
        };
        let legacy = matches!(&selector, GitSelector::Rev(rev)
            if subdir.is_none() && folder == legacy_vendor_folder(&git, rev));
        if !legacy && folder != vendor_folder(&git, subdir.as_deref(), &selector.folder_key()) {
            return None;
        }
        let commit = get("commit")?.to_string();
        let sha256 = get("sha256")?.to_string();
        entries.push(LockEntry {
            folder: folder.to_string(),
            git,
            subdir,
            selector,
            commit,
            sha256,
        });
    }
    Some(entries)
}

pub fn read_lock(path: &Path) -> Option<Vec<LockEntry>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        _ => return None,
    }
    let file = crate::load::open_regular_nonblocking(path).ok()?;
    let mut text = String::new();
    file.take(MO_LIMIT_LOCK_SIZE + 1)
        .read_to_string(&mut text)
        .ok()?;
    read_lock_str(&text)
}

pub fn lock_text(entries: &[LockEntry]) -> String {
    let mut out = String::from("# Written by mo deps. Do not edit.\n[packages]\n");
    for entry in entries {
        let _ = write!(out, "{} = {{ git = \"{}\"", entry.folder, entry.git);
        if let Some(ref sub) = entry.subdir {
            let _ = write!(out, ", subdir = \"{sub}\"");
        }
        match &entry.selector {
            GitSelector::Version(ver) => {
                let _ = write!(out, ", version = \"{ver}\"");
            }
            GitSelector::Rev(rev) => {
                let _ = write!(out, ", rev = \"{rev}\"");
            }
        }
        let _ = writeln!(
            out,
            ", commit = \"{}\", sha256 = \"{}\" }}",
            entry.commit, entry.sha256
        );
    }
    out
}
