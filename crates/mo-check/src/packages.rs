use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use mo_def::limits::{MO_LIMIT_MANIFEST_SIZE, MO_LIMIT_PACKAGE_FILES, MO_LIMIT_PACKAGE_SIZE};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitDependency {
    pub git: String,
    pub rev: String,
    pub folder: String,
    pub fetched: bool,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockEntry {
    pub folder: String,
    pub git: String,
    pub rev: String,
    pub commit: String,
    pub sha256: String,
}

pub const VENDOR_FOLDER: &str = ".mo/deps";
pub const LOCK_FILE: &str = "mo.lock";

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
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

pub fn vendor_folder(git: &str, rev: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(git.as_bytes());
    hasher.update([0]);
    hasher.update(rev.as_bytes());
    let stem = git.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let stem = stem.strip_suffix(".git").unwrap_or(stem);
    let name: String = stem
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(32)
        .collect();
    format!("{name}-{}", &hex(&hasher.finalize())[..12])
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

fn quoted<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let rest = &text[text.find(&format!("{key} = \""))? + key.len() + 4..];
    Some(&rest[..rest.find('"')?])
}

pub fn read_lock(path: &Path) -> Option<Vec<LockEntry>> {
    let text = match fs::read(path) {
        Ok(bytes) if bytes.len() as u64 <= MO_LIMIT_MANIFEST_SIZE => {
            String::from_utf8(bytes).ok()?
        }
        Ok(_) => return None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let mut entries = Vec::new();
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') || line == "[packages]" {
            continue;
        }
        let (folder, table) = line.split_once(" = { ")?;
        entries.push(LockEntry {
            folder: folder.to_string(),
            git: quoted(table, "git")?.to_string(),
            rev: quoted(table, "rev")?.to_string(),
            commit: quoted(table, "commit")?.to_string(),
            sha256: quoted(table, "sha256")?.to_string(),
        });
    }
    Some(entries)
}

pub fn lock_text(entries: &[LockEntry]) -> String {
    let mut out = String::from("# Written by mo deps. Do not edit.\n[packages]\n");
    for entry in entries {
        let _ = writeln!(
            out,
            "{} = {{ git = \"{}\", rev = \"{}\", commit = \"{}\", sha256 = \"{}\" }}",
            entry.folder, entry.git, entry.rev, entry.commit, entry.sha256
        );
    }
    out
}
