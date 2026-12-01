use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Command as Process;

use mo_base::{DiagBag, SourceMap};
use mo_check::git_dependencies;
use mo_check::packages::{
    GitDependency, LOCK_FILE, LockEntry, VENDOR_FOLDER, lock_text, read_lock, tree_sha256,
};
use mo_def::limits::MO_LIMIT_DEPENDENCIES;

use crate::cli::Cli;
use crate::render::write_diagnostics;

fn git(folder: &Path, arguments: &[&str]) -> Result<String, String> {
    let ran = Process::new("git")
        .arg("-C")
        .arg(folder)
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "advice.detachedHead=false",
        ])
        .args(arguments)
        .env("GIT_ALLOW_PROTOCOL", "https:ssh:file")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|error| format!("git can't be run: {error}"))?;
    match ran.status.success() {
        true => Ok(String::from_utf8_lossy(&ran.stdout).trim().to_string()),
        false => Err(format!(
            "git {} failed: {}",
            arguments[0],
            String::from_utf8_lossy(&ran.stderr).trim()
        )),
    }
}

fn fetch(
    root: &Path,
    dep: &GitDependency,
    recorded: Option<&LockEntry>,
) -> Result<LockEntry, String> {
    let scratch = root.join(VENDOR_FOLDER).join(format!("{}.tmp", dep.folder));
    let fetched = fetch_into(&scratch, root, dep, recorded);
    if fetched.is_err() {
        let _ = fs::remove_dir_all(&scratch);
    }
    fetched
}

fn fetch_into(
    scratch: &Path,
    root: &Path,
    dep: &GitDependency,
    recorded: Option<&LockEntry>,
) -> Result<LockEntry, String> {
    let folder = root.join(VENDOR_FOLDER).join(&dep.folder);
    let io = |error: std::io::Error| format!("{}: {error}", scratch.display());
    if scratch.exists() {
        fs::remove_dir_all(scratch).map_err(io)?;
    }
    fs::create_dir_all(scratch).map_err(io)?;
    git(scratch, &["init", "-q"])?;
    git(
        scratch,
        &["fetch", "-q", "--depth", "1", "--", &dep.git, &dep.rev],
    )?;
    git(scratch, &["checkout", "-q", "FETCH_HEAD"])?;
    let commit = git(scratch, &["rev-parse", "HEAD"])?;
    fs::remove_dir_all(scratch.join(".git")).map_err(io)?;
    let sha256 = tree_sha256(scratch).ok_or_else(|| {
        format!(
            "{} at {} holds a symbolic link or is too large to be a package",
            dep.git, dep.rev
        )
    })?;
    if let Some(recorded) = recorded
        && recorded.sha256 != sha256
    {
        return Err(format!(
            "{} at {} is no longer what mo.lock records (commit {} then, {commit} now); \
             run mo deps --update to accept it",
            dep.git, dep.rev, recorded.commit
        ));
    }
    if folder.exists() {
        fs::remove_dir_all(&folder).map_err(io)?;
    }
    fs::rename(scratch, &folder).map_err(io)?;
    Ok(LockEntry {
        folder: dep.folder.clone(),
        git: dep.git.clone(),
        rev: dep.rev.clone(),
        commit,
        sha256,
    })
}

fn resolve(
    start: &Path,
    update: bool,
    output: &mut dyn Write,
    diags: &mut DiagBag,
) -> Result<(), String> {
    let mut update = update;
    for _ in 0..=MO_LIMIT_DEPENDENCIES {
        let Some((root, deps)) = git_dependencies(start, diags) else {
            return Err(String::new());
        };
        let root = root.ok_or("no mo.toml in this folder or a folder above it")?;
        let lock_path = root.join(LOCK_FILE);
        if std::mem::take(&mut update) && lock_path.exists() {
            fs::remove_file(&lock_path).map_err(|error| format!("mo.lock: {error}"))?;
            continue;
        }
        let mut lock = read_lock(&lock_path).ok_or("mo.lock can't be read")?;
        let vendor = root.join(VENDOR_FOLDER);
        if deps.iter().all(|dep| dep.fetched) {
            lock.retain(|entry| deps.iter().any(|dep| dep.folder == entry.folder));
            for entry in fs::read_dir(&vendor).into_iter().flatten().flatten() {
                if !lock
                    .iter()
                    .any(|kept| entry.file_name() == kept.folder.as_str())
                {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
            if !lock.is_empty() || lock_path.exists() {
                fs::write(&lock_path, lock_text(&lock))
                    .map_err(|error| format!("mo.lock: {error}"))?;
            }
            for entry in &lock {
                let _ = writeln!(output, "{} {} {}", entry.git, entry.rev, entry.commit);
            }
            return Ok(());
        }
        for dep in deps.iter().filter(|dep| !dep.fetched) {
            let recorded = lock.iter().position(|entry| {
                entry.folder == dep.folder && entry.git == dep.git && entry.rev == dep.rev
            });
            let entry = fetch(&root, dep, recorded.map(|at| &lock[at]))?;
            lock.retain(|kept| kept.folder != entry.folder);
            lock.push(entry);
        }
        lock.sort_by(|a, b| a.folder.cmp(&b.folder));
        fs::write(&lock_path, lock_text(&lock)).map_err(|error| format!("mo.lock: {error}"))?;
    }
    Err("the program declares too many dependencies".to_string())
}

pub fn run_deps(cli: &Cli, output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    let mut diags = DiagBag::new();
    let start = match std::env::current_dir() {
        Ok(folder) => folder,
        Err(error) => {
            let _ = writeln!(errors, "mo deps: {error}");
            return 1;
        }
    };
    let saved = git_dependencies(&start, &mut DiagBag::new())
        .and_then(|(root, _)| root)
        .map(|root| root.join(LOCK_FILE))
        .and_then(|path| fs::read(&path).ok().map(|bytes| (path, bytes)));
    match resolve(&start, cli.update, output, &mut diags) {
        Ok(()) => 0,
        Err(reason) => {
            if let Some((path, bytes)) = saved
                && cli.update
            {
                let _ = fs::write(path, bytes);
            }
            if reason.is_empty() {
                return write_diagnostics(
                    output,
                    errors,
                    cli.json,
                    cli.command,
                    &SourceMap::new(),
                    &mut diags,
                    None,
                );
            }
            let _ = writeln!(errors, "mo deps: {reason}");
            1
        }
    }
}
