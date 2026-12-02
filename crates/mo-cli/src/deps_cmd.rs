use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use mo_base::{DiagBag, SourceMap};
use mo_check::collect_mvs_snapshot;
use mo_check::packages::{
    GitDependency, GitSelector, LOCK_FILE, LockEntry, SemVer, VENDOR_FOLDER, lock_text, read_lock,
    subdir_rel_tags, tree_sha256, vendor_folder,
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

fn git_ls_remote_tags(git_url: &str) -> Result<HashMap<String, String>, String> {
    let ran = Process::new("git")
        .args([
            "-c",
            "core.autocrlf=false",
            "ls-remote",
            "--tags",
            "--refs",
            "--",
            git_url,
        ])
        .env("GIT_ALLOW_PROTOCOL", "https:ssh:file")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|error| format!("git can't be run: {error}"))?;
    if !ran.status.success() {
        return Err(format!(
            "git ls-remote failed for {}: {}",
            git_url,
            String::from_utf8_lossy(&ran.stderr).trim()
        ));
    }
    let mut tags = HashMap::new();
    let stdout = String::from_utf8_lossy(&ran.stdout);
    for line in stdout.lines() {
        let Some((sha, refname)) = line.split_once('\t') else {
            continue;
        };
        if let Some(tag) = refname.strip_prefix("refs/tags/") {
            tags.insert(tag.to_string(), sha.trim().to_string());
        }
    }
    Ok(tags)
}

fn resolve_version_tag(
    git_url: &str,
    subdir: Option<&str>,
    version: SemVer,
    tag_cache: &mut HashMap<String, HashMap<String, String>>,
) -> Result<String, String> {
    let tags = match tag_cache.get(git_url) {
        Some(cached) => cached,
        None => {
            let fetched = git_ls_remote_tags(git_url)?;
            tag_cache.insert(git_url.to_string(), fetched);
            tag_cache
                .get(git_url)
                .ok_or_else(|| "tag cache lookup failed".to_string())?
        }
    };
    for cand in subdir_rel_tags(subdir, version) {
        if tags.contains_key(&cand) {
            return Ok(cand);
        }
    }
    match subdir {
        Some(sub) => Err(format!(
            "{git_url} (subdir {sub}) has no git tag matching version {version}"
        )),
        None => Err(format!(
            "{git_url} has no git tag matching version {version}"
        )),
    }
}

fn extract_subdir(clone_dir: &Path, subdir: &str, dest: &Path) -> Result<(), String> {
    let mut cur = clone_dir.to_path_buf();
    for seg in subdir.split('/') {
        cur.push(seg);
        let meta = fs::symlink_metadata(&cur)
            .map_err(|_| format!("subdir '{subdir}' does not exist in checked out repository"))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "subdir '{subdir}' traverses a symbolic link, which is not permitted"
            ));
        }
        if !meta.is_dir() {
            return Err(format!("subdir '{subdir}' is not a directory"));
        }
    }
    fs::rename(&cur, dest).map_err(|error| format!("{}: {error}", dest.display()))?;
    Ok(())
}

fn fetch(
    root: &Path,
    git_url: &str,
    subdir: Option<&str>,
    selector: &GitSelector,
    fetch_ref: &str,
    folder_name: &str,
    recorded: Option<&LockEntry>,
) -> Result<LockEntry, String> {
    let scratch = root.join(VENDOR_FOLDER).join(format!("{folder_name}.tmp"));
    let clone_scratch = subdir.is_some().then(|| {
        root.join(VENDOR_FOLDER)
            .join(format!("{folder_name}.clone.tmp"))
    });
    let fetched = fetch_into(
        &scratch,
        clone_scratch.as_deref(),
        root,
        git_url,
        subdir,
        selector,
        fetch_ref,
        folder_name,
        recorded,
    );
    if fetched.is_err() {
        let _ = fs::remove_dir_all(&scratch);
    }
    if let Some(ref clone_dir) = clone_scratch {
        let _ = fs::remove_dir_all(clone_dir);
    }
    fetched
}

#[expect(
    clippy::too_many_arguments,
    reason = "atomic git fetch, optional subdir extraction, lock verification, and LockEntry assembly"
)]
fn fetch_into(
    scratch: &Path,
    clone_scratch: Option<&Path>,
    root: &Path,
    git_url: &str,
    subdir: Option<&str>,
    selector: &GitSelector,
    fetch_ref: &str,
    folder_name: &str,
    recorded: Option<&LockEntry>,
) -> Result<LockEntry, String> {
    let folder = root.join(VENDOR_FOLDER).join(folder_name);
    let io = |error: std::io::Error| format!("{}: {error}", scratch.display());
    if scratch.exists() {
        fs::remove_dir_all(scratch).map_err(io)?;
    }
    let work_dir = clone_scratch.unwrap_or(scratch);
    if work_dir.exists() {
        fs::remove_dir_all(work_dir).map_err(io)?;
    }
    fs::create_dir_all(work_dir).map_err(io)?;
    git(work_dir, &["init", "-q"])?;
    git(
        work_dir,
        &["fetch", "-q", "--depth", "1", "--", git_url, fetch_ref],
    )?;
    git(work_dir, &["checkout", "-q", "FETCH_HEAD"])?;
    let commit = git(work_dir, &["rev-parse", "HEAD"])?;
    fs::remove_dir_all(work_dir.join(".git")).map_err(io)?;
    if let (Some(clone_dir), Some(sub)) = (clone_scratch, subdir) {
        extract_subdir(clone_dir, sub, scratch)?;
        let _ = fs::remove_dir_all(clone_dir);
    }
    let sha256 = tree_sha256(scratch).ok_or_else(|| {
        format!("{git_url} at {fetch_ref} holds a symbolic link or is too large to be a package")
    })?;
    if let Some(recorded) = recorded
        && recorded.sha256 != sha256
    {
        return Err(format!(
            "{git_url} at {fetch_ref} is no longer what mo.lock records (commit {} then, {commit} now); \
             run mo deps --update to accept it",
            recorded.commit
        ));
    }
    if folder.exists() {
        fs::remove_dir_all(&folder).map_err(io)?;
    }
    fs::rename(scratch, &folder).map_err(io)?;
    Ok(LockEntry {
        folder: folder_name.to_string(),
        git: git_url.to_string(),
        subdir: subdir.map(ToOwned::to_owned),
        version: match selector {
            GitSelector::Version(v) => Some(v.to_string()),
            GitSelector::Rev(_) => None,
        },
        rev: fetch_ref.to_string(),
        commit,
        sha256,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum MvsGroupKey {
    Rev(String),
    Stream((u64, Option<u64>)),
}

#[derive(Debug, Clone)]
struct AggregatedTarget {
    git: String,
    subdir: Option<String>,
    selector: GitSelector,
    folder: String,
    all_fetched: bool,
}

fn aggregate_mvs_targets(reqs: &[GitDependency]) -> Vec<AggregatedTarget> {
    let mut order: Vec<(String, Option<String>, MvsGroupKey)> = Vec::new();
    let mut map: HashMap<(String, Option<String>, MvsGroupKey), AggregatedTarget> = HashMap::new();
    for req in reqs {
        let gkey = match &req.selector {
            GitSelector::Rev(r) => (
                req.git.clone(),
                req.subdir.clone(),
                MvsGroupKey::Rev(r.clone()),
            ),
            GitSelector::Version(v) => (
                req.git.clone(),
                req.subdir.clone(),
                MvsGroupKey::Stream(v.stream_key()),
            ),
        };
        if let Some(existing) = map.get_mut(&gkey) {
            existing.all_fetched &= req.fetched;
            if let (GitSelector::Version(cur_v), GitSelector::Version(new_v)) =
                (&existing.selector, &req.selector)
                && *new_v > *cur_v
            {
                existing.selector = GitSelector::Version(*new_v);
                existing.folder = req.folder.clone();
                existing.all_fetched &= req.fetched;
            }
        } else {
            order.push(gkey.clone());
            map.insert(
                gkey,
                AggregatedTarget {
                    git: req.git.clone(),
                    subdir: req.subdir.clone(),
                    selector: req.selector.clone(),
                    folder: req.folder.clone(),
                    all_fetched: req.fetched,
                },
            );
        }
    }
    order.into_iter().filter_map(|k| map.remove(&k)).collect()
}

fn match_lock_folder<'a>(
    lock: &'a [LockEntry],
    target: &AggregatedTarget,
) -> Option<&'a LockEntry> {
    match &target.selector {
        GitSelector::Rev(rev) => lock
            .iter()
            .find(|e| e.git == target.git && e.subdir == target.subdir && e.rev == *rev),
        GitSelector::Version(ver) => lock
            .iter()
            .filter(|e| e.git == target.git && e.subdir == target.subdir)
            .filter_map(|e| {
                let lv = e.version.as_deref().and_then(SemVer::parse)?;
                (lv.compatible_with(*ver) && lv >= *ver).then_some((lv, e))
            })
            .max_by_key(|(lv, _)| *lv)
            .map(|(_, e)| e),
    }
}

fn find_lock_root(start: &Path) -> Option<PathBuf> {
    let mut cur = fs::canonicalize(start).ok()?;
    loop {
        if cur.join("mo.toml").is_file() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn resolve(
    start: &Path,
    update: bool,
    output: &mut dyn Write,
    diags: &mut DiagBag,
) -> Result<(), String> {
    let mut update = update;
    let mut tag_cache: HashMap<String, HashMap<String, String>> = HashMap::new();
    if update && let Some(root) = find_lock_root(start) {
        let lock_path = root.join(LOCK_FILE);
        if lock_path.exists() {
            fs::remove_file(&lock_path).map_err(|error| format!("mo.lock: {error}"))?;
        }
        update = false;
    }
    for _ in 0..=MO_LIMIT_DEPENDENCIES {
        let Some(snapshot) = collect_mvs_snapshot(start, diags) else {
            return Err(String::new());
        };
        let root = snapshot
            .lock_root
            .ok_or("no mo.toml in this folder or a folder above it")?;
        let lock_path = root.join(LOCK_FILE);
        if std::mem::take(&mut update) && lock_path.exists() {
            fs::remove_file(&lock_path).map_err(|error| format!("mo.lock: {error}"))?;
            continue;
        }
        let mut lock = read_lock(&lock_path).ok_or("mo.lock can't be read")?;
        let targets = aggregate_mvs_targets(&snapshot.requirements);
        let vendor = root.join(VENDOR_FOLDER);
        if snapshot.requirements.iter().all(|dep| dep.fetched) {
            let active_folders: HashSet<String> = targets
                .iter()
                .filter_map(|t| match_lock_folder(&lock, t).map(|e| e.folder.clone()))
                .collect();
            lock.retain(|entry| active_folders.contains(&entry.folder));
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
        for target in targets.iter().filter(|t| !t.all_fetched) {
            let fetch_ref = match &target.selector {
                GitSelector::Rev(r) => r.clone(),
                GitSelector::Version(v) => {
                    resolve_version_tag(&target.git, target.subdir.as_deref(), *v, &mut tag_cache)?
                }
            };
            let target_folder = vendor_folder(
                &target.git,
                target.subdir.as_deref(),
                &target.selector.folder_key(),
            );
            let recorded = lock.iter().position(|entry| {
                entry.folder == target_folder
                    && entry.git == target.git
                    && entry.subdir == target.subdir
            });
            let entry = fetch(
                &root,
                &target.git,
                target.subdir.as_deref(),
                &target.selector,
                &fetch_ref,
                &target_folder,
                recorded.map(|at| &lock[at]),
            )?;
            if let GitSelector::Version(sel_v) = target.selector {
                let stream = sel_v.stream_key();
                lock.retain(|kept| {
                    !(kept.git == target.git
                        && kept.subdir == target.subdir
                        && kept
                            .version
                            .as_deref()
                            .and_then(SemVer::parse)
                            .is_some_and(|lv| lv.stream_key() == stream))
                });
            }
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
    let saved = find_lock_root(&start)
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
