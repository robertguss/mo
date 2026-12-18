use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use mo_base::{DiagBag, Diagnostic, SourceMap, Span};
use mo_check::collect_mvs_snapshot;
use mo_check::packages::{
    GitDependency, GitSelector, LOCK_FILE, LockEntry, SemVer, VENDOR_FOLDER, lock_text, read_lock,
    select_lock, subdir_rel_tags, tree_sha256, vendor_folder,
};
use mo_def::ErrorCode;
use mo_def::limits::{
    MO_LIMIT_DEPENDENCIES, MO_LIMIT_GIT_OUTPUT, MO_LIMIT_GIT_TIMEOUT_SECONDS, MO_LIMIT_LOCK_SIZE,
    MO_LIMIT_PACKAGE_FILES, MO_LIMIT_PACKAGE_SIZE,
};

use crate::cli::Cli;
use crate::render::write_diagnostics;

const MAX_PACKAGE_TREE_DEPTH: usize = 64;
const STAGE_STATE_FILE: &str = ".state";

fn kill_git_child(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(raw) = i32::try_from(child.id())
        && let Some(pid) = rustix::process::Pid::from_raw(raw)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
}

fn git_with_protocol_timeout(
    folder: &Path,
    allow_file: bool,
    arguments: &[&str],
    timeout: Duration,
) -> Result<String, String> {
    let (file_policy, protocols) = if allow_file {
        ("protocol.file.allow=user", "https:ssh:file")
    } else {
        ("protocol.file.allow=never", "https:ssh")
    };
    let mut cmd = Process::new("git");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.arg("-C")
        .arg(folder)
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "advice.detachedHead=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.pager=cat",
            "-c",
            "credential.helper=",
            "-c",
            "submodule.recurse=false",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            file_policy,
            "--literal-pathspecs",
        ])
        .args(arguments);
    for var in [
        "GIT_CONFIG",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_TEMPLATE_DIR",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_SSH",
        "GIT_SSH_COMMAND",
        "GIT_ASKPASS",
        "SSH_ASKPASS",
        "GIT_EXTERNAL_DIFF",
        "GIT_PROXY_COMMAND",
        "GIT_EXEC_PATH",
    ] {
        cmd.env_remove(var);
    }
    let mut child = cmd
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", protocols)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("git can't be run: {error}"))?;
    let stdout = child.stdout.take().ok_or("missing Git stdout pipe")?;
    let stderr = child.stderr.take().ok_or("missing Git stderr pipe")?;
    let output_exceeded = Arc::new(AtomicBool::new(false));
    let spawn_reader = |mut pipe: Box<dyn Read + Send>, exceeded: Arc<AtomicBool>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let res = (&mut pipe)
                .take(MO_LIMIT_GIT_OUTPUT + 1)
                .read_to_end(&mut bytes);
            if res
                .as_ref()
                .is_ok_and(|_| bytes.len() as u64 > MO_LIMIT_GIT_OUTPUT)
            {
                exceeded.store(true, Ordering::Relaxed);
            }
            res.map(|_| bytes)
        })
    };
    let out_handle = spawn_reader(Box::new(stdout), Arc::clone(&output_exceeded));
    let err_handle = spawn_reader(Box::new(stderr), Arc::clone(&output_exceeded));
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        if output_exceeded.load(Ordering::Relaxed) {
            kill_git_child(&mut child);
            break child.wait();
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    timed_out = true;
                    kill_git_child(&mut child);
                    break child.wait();
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            Err(error) => break Err(error),
        }
    };
    let cmd_name = arguments.first().copied().unwrap_or("command");
    let io_error = |error: std::io::Error| format!("git {cmd_name} failed: {error}");
    let status = status.map_err(io_error)?;
    if timed_out {
        return Err(format!(
            "git {cmd_name} timed out after {}s",
            timeout.as_secs()
        ));
    }
    let out = out_handle
        .join()
        .map_err(|_| "the Git stdout reader failed")?
        .map_err(io_error)?;
    let err = err_handle
        .join()
        .map_err(|_| "the Git stderr reader failed")?
        .map_err(io_error)?;
    if out.len() as u64 > MO_LIMIT_GIT_OUTPUT || err.len() as u64 > MO_LIMIT_GIT_OUTPUT {
        return Err(format!("git {cmd_name} produced too much output"));
    }
    if status.success() {
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    } else {
        Err(format!(
            "git {cmd_name} failed: {}",
            String::from_utf8_lossy(&err).trim()
        ))
    }
}

fn git_with_protocol(
    folder: &Path,
    allow_file: bool,
    arguments: &[&str],
) -> Result<String, String> {
    git_with_protocol_timeout(
        folder,
        allow_file,
        arguments,
        Duration::from_secs(MO_LIMIT_GIT_TIMEOUT_SECONDS),
    )
}

fn git(folder: &Path, arguments: &[&str]) -> Result<String, String> {
    git_with_protocol(folder, false, arguments)
}

fn validate_git_tree_before_checkout(work_dir: &Path, subdir: Option<&str>) -> Result<(), String> {
    let mut args = vec!["ls-tree", "-r", "-z", "-l", "FETCH_HEAD"];
    if let Some(sub) = subdir {
        args.push("--");
        args.push(sub);
    }
    let listing = git(work_dir, &args)?;
    let mut files_left = MO_LIMIT_PACKAGE_FILES;
    let mut bytes_left = MO_LIMIT_PACKAGE_SIZE;
    for entry in listing.split('\0') {
        if entry.is_empty() {
            continue;
        }
        let Some((meta, path)) = entry.split_once('\t') else {
            return Err("malformed git tree entry".to_string());
        };
        let mut parts = meta.split_whitespace();
        let mode = parts.next().unwrap_or("");
        let _kind = parts.next().unwrap_or("");
        let _oid = parts.next().unwrap_or("");
        let size_str = parts.next().unwrap_or("0");
        if mode == "120000" {
            return Err(format!(
                "package contains a symbolic link '{path}', which is not permitted"
            ));
        }
        if mode == "160000" {
            return Err(format!(
                "package contains a git submodule '{path}', which is not permitted"
            ));
        }
        if path.split('/').count() > MAX_PACKAGE_TREE_DEPTH + 1 {
            return Err(format!(
                "package exceeds maximum directory nesting depth ({MAX_PACKAGE_TREE_DEPTH})"
            ));
        }
        if files_left == 0 {
            return Err(format!(
                "package exceeds the maximum file count ({MO_LIMIT_PACKAGE_FILES})"
            ));
        }
        let size = size_str
            .parse::<u64>()
            .map_err(|_| format!("unreadable size for git tree entry '{path}'"))?;
        if size > bytes_left {
            return Err(format!(
                "package exceeds the maximum size ({MO_LIMIT_PACKAGE_SIZE} bytes)"
            ));
        }
        files_left -= 1;
        bytes_left -= size;
    }
    Ok(())
}

fn resolve_version_tag(
    work_dir: &Path,
    git_url: &str,
    subdir: Option<&str>,
    version: SemVer,
) -> Result<(String, String), String> {
    let refs: Vec<_> = subdir_rel_tags(subdir, version)
        .into_iter()
        .filter(|tag| !tag.contains(['*', '?', '[']))
        .map(|tag| format!("refs/tags/{tag}"))
        .collect();
    let mut args = vec!["ls-remote", "--tags", "--refs", "--", git_url];
    args.extend(refs.iter().map(String::as_str));
    let advertised = git_with_protocol(work_dir, git_url.starts_with("file://"), &args)?;
    for candidate in refs {
        if let Some(oid) = advertised.lines().find_map(|line| {
            let (oid, reference) = line.split_once('\t')?;
            (reference == candidate).then_some(oid)
        }) {
            return Ok((candidate, oid.to_string()));
        }
    }
    let where_ = subdir.map_or_else(String::new, |sub| format!(" (subdir {sub})"));
    Err(format!(
        "{git_url}{where_} has no git tag matching version {version}"
    ))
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

fn validate_extracted_tree(root: &Path) -> Result<(), String> {
    fn walk(
        dir: &Path,
        rel: &str,
        depth: usize,
        files_left: &mut u64,
        bytes_left: &mut u64,
    ) -> Result<(), String> {
        if depth > MAX_PACKAGE_TREE_DEPTH {
            return Err(format!(
                "package exceeds maximum directory nesting depth ({MAX_PACKAGE_TREE_DEPTH})"
            ));
        }
        let entries = fs::read_dir(dir)
            .map_err(|error| format!("reading extracted package '{}': {error}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("reading package entry: {error}"))?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "package contains a non-UTF-8 file name".to_string())?;
            let path = entry.path();
            let shown = format!("{rel}{name}");
            let meta = fs::symlink_metadata(&path)
                .map_err(|error| format!("inspecting package entry '{shown}': {error}"))?;
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "package contains a symbolic link '{shown}', which is not permitted"
                ));
            }
            if meta.is_dir() {
                if *files_left == 0 {
                    return Err(format!(
                        "package exceeds the maximum file count ({MO_LIMIT_PACKAGE_FILES})"
                    ));
                }
                *files_left -= 1;
                walk(
                    &path,
                    &format!("{shown}/"),
                    depth + 1,
                    files_left,
                    bytes_left,
                )?;
            } else if meta.is_file() {
                if *files_left == 0 {
                    return Err(format!(
                        "package exceeds the maximum file count ({MO_LIMIT_PACKAGE_FILES})"
                    ));
                }
                let size = meta.len();
                if size > *bytes_left {
                    return Err(format!(
                        "package exceeds the maximum size ({MO_LIMIT_PACKAGE_SIZE} bytes)"
                    ));
                }
                *files_left -= 1;
                *bytes_left -= size;
            } else {
                return Err(format!(
                    "package contains non-regular file '{shown}', which is not permitted"
                ));
            }
        }
        Ok(())
    }

    let mut files_left = MO_LIMIT_PACKAGE_FILES;
    let mut bytes_left = MO_LIMIT_PACKAGE_SIZE;
    walk(root, "", 0, &mut files_left, &mut bytes_left)
}

fn fetch(
    vendor: &Path,
    target: &AggregatedTarget,
    selector: GitSelector,
    recorded: Option<&LockEntry>,
) -> Result<LockEntry, String> {
    let git_url = &target.git;
    let subdir = target.subdir.as_deref();
    let folder = recorded.map_or_else(
        || vendor_folder(git_url, subdir, &selector.folder_key()),
        |entry| entry.folder.clone(),
    );
    let scratch = vendor.join(format!("{folder}.tmp"));
    let clone_scratch = vendor.join(format!("{folder}.clone.tmp"));
    let work_dir = if subdir.is_some() {
        &clone_scratch
    } else {
        &scratch
    };
    let io = |error: std::io::Error| format!("{}: {error}", work_dir.display());
    fs::create_dir(work_dir).map_err(io)?;
    git(work_dir, &["init", "-q", "--template="])?;
    let (fetch_ref, expected_oid) = match &selector {
        GitSelector::Rev(rev) => (rev.clone(), None),
        GitSelector::Version(ver) => {
            let (reference, oid) = resolve_version_tag(work_dir, git_url, subdir, *ver)?;
            (reference, Some(oid))
        }
    };
    git_with_protocol(
        work_dir,
        git_url.starts_with("file://"),
        &[
            "fetch",
            "-q",
            "--depth",
            "1",
            "--no-tags",
            "--",
            git_url,
            &fetch_ref,
        ],
    )?;
    if let Some(expected) = expected_oid
        && git(work_dir, &["rev-parse", "FETCH_HEAD"])? != expected
    {
        return Err(format!("{git_url} at {fetch_ref} changed during fetch"));
    }
    let commit = git(work_dir, &["rev-parse", "FETCH_HEAD^{commit}"])?;
    let moved = || {
        format!(
            "{git_url} at {fetch_ref} is no longer what mo.lock records; run mo deps --update to accept it"
        )
    };
    if recorded.is_some_and(|entry| entry.commit != commit) {
        return Err(moved());
    }
    validate_git_tree_before_checkout(work_dir, subdir)
        .map_err(|reason| format!("{git_url} at {fetch_ref}: {reason}"))?;
    if let Some(sub) = subdir {
        git(work_dir, &["checkout", "-q", "FETCH_HEAD", "--", sub])?;
        extract_subdir(work_dir, sub, &scratch)?;
        fs::remove_dir_all(work_dir).map_err(io)?;
    } else {
        git(work_dir, &["checkout", "-q", "FETCH_HEAD"])?;
        fs::remove_dir_all(work_dir.join(".git")).map_err(io)?;
    }
    validate_extracted_tree(&scratch)
        .map_err(|reason| format!("{git_url} at {fetch_ref}: {reason}"))?;
    let sha256 = tree_sha256(&scratch).ok_or_else(|| {
        format!("{git_url} at {fetch_ref} holds a symbolic link or is too large to be a package")
    })?;
    if recorded.is_some_and(|entry| entry.sha256 != sha256) {
        return Err(moved());
    }
    fs::rename(&scratch, vendor.join(&folder)).map_err(io)?;
    Ok(LockEntry {
        folder,
        git: target.git.clone(),
        subdir: target.subdir.clone(),
        selector,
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
            }
        } else {
            order.push(gkey.clone());
            map.insert(
                gkey,
                AggregatedTarget {
                    git: req.git.clone(),
                    subdir: req.subdir.clone(),
                    selector: req.selector.clone(),
                    all_fetched: req.fetched,
                },
            );
        }
    }
    order.into_iter().filter_map(|k| map.remove(&k)).collect()
}

struct Stage {
    dir: PathBuf,
    keep_backup: bool,
}

impl Drop for Stage {
    fn drop(&mut self) {
        if !self.keep_backup {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn write_stage_state(dir: &Path, contents: &str) -> std::io::Result<()> {
    let tmp = dir.join(".state.tmp");
    let final_path = dir.join(STAGE_STATE_FILE);
    let mut file = fs::File::create(&tmp)?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &final_path)
}

fn recover_abandoned_stage(dir: &Path, vendor: &Path) -> Result<(), String> {
    let err = |error| {
        format!(
            "recovering interrupted dependency stage {}: {error}",
            dir.display()
        )
    };
    let state_text = fs::read_to_string(dir.join(STAGE_STATE_FILE)).unwrap_or_default();
    let mut lines = state_text.lines();
    if lines.next() == Some("committing") && dir.join(LOCK_FILE).exists() {
        let backup = dir.join(".backup");
        fs::create_dir_all(vendor).map_err(err)?;
        for folder in lines {
            if folder.is_empty()
                || folder.contains('/')
                || folder.contains('\\')
                || folder == "."
                || folder == ".."
            {
                continue;
            }
            let dest = vendor.join(folder);
            let saved = backup.join(folder);
            let staged = dir.join(folder);
            if saved.exists() {
                if dest.exists() {
                    fs::remove_dir_all(&dest).map_err(err)?;
                }
                fs::rename(&saved, &dest).map_err(err)?;
            } else if dest.exists() && !staged.exists() {
                fs::remove_dir_all(&dest).map_err(err)?;
            }
        }
    }
    fs::remove_dir_all(dir).map_err(err)?;
    Ok(())
}

impl Stage {
    fn open(vendor: &Path) -> Result<Self, String> {
        let parent = vendor.parent().ok_or("vendor folder has no parent")?;
        fs::create_dir_all(parent).map_err(|error| format!(".mo: {error}"))?;
        let dir = parent.join("deps-stage");
        if dir.exists() {
            recover_abandoned_stage(&dir, vendor)?;
        }
        fs::create_dir(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        write_stage_state(&dir, "staging\n")
            .map_err(|error| format!("{}: {error}", dir.display()))?;
        Ok(Self {
            dir,
            keep_backup: false,
        })
    }

    fn publish(
        &mut self,
        vendor: &Path,
        lock_path: &Path,
        old: &[LockEntry],
        lock: &[LockEntry],
    ) -> Result<(), String> {
        let text = lock_text(lock);
        if text.len() as u64 > MO_LIMIT_LOCK_SIZE {
            return Err("mo.lock exceeds the lockfile size limit".to_string());
        }
        let staged_lock = self.dir.join(LOCK_FILE);
        let backup = self.dir.join(".backup");
        let staged_vendor = &self.dir;
        let err = |error| format!("committing dependencies: {error}");
        fs::write(&staged_lock, text).map_err(err)?;
        fs::create_dir(&backup).map_err(err)?;
        if !lock.is_empty() {
            fs::create_dir_all(vendor).map_err(err)?;
        }
        let mut commit_state = String::from("committing\n");
        for entry in lock {
            if staged_vendor.join(&entry.folder).is_dir() {
                commit_state.push_str(&entry.folder);
                commit_state.push('\n');
            }
        }
        write_stage_state(&self.dir, &commit_state).map_err(err)?;
        let mut moved = Vec::new();
        let result = (|| -> std::io::Result<()> {
            for entry in lock {
                let staged = staged_vendor.join(&entry.folder);
                if !staged.is_dir() {
                    continue;
                }
                let dest = vendor.join(&entry.folder);
                let saved = backup.join(&entry.folder);
                let index = moved.len();
                match fs::rename(&dest, &saved) {
                    Ok(()) => moved.push((entry, true, false)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        moved.push((entry, false, false));
                    }
                    Err(error) => return Err(error),
                }
                fs::rename(&staged, &dest)?;
                moved[index].2 = true;
            }
            fs::rename(&staged_lock, lock_path)
        })();
        if let Err(error) = result {
            let mut rollback_error = None;
            for (entry, had_old, installed) in moved.into_iter().rev() {
                let dest = vendor.join(&entry.folder);
                if installed
                    && let Err(error) = fs::rename(&dest, staged_vendor.join(&entry.folder))
                {
                    rollback_error = Some(error);
                    continue;
                }
                if had_old && let Err(error) = fs::rename(backup.join(&entry.folder), &dest) {
                    rollback_error = Some(error);
                }
            }
            if let Some(rollback_error) = rollback_error {
                self.keep_backup = true;
                return Err(format!(
                    "{}; could not restore dependency cache: {rollback_error}; backups are in {}",
                    err(error),
                    backup.display()
                ));
            }
            return Err(err(error));
        }
        for entry in old {
            if !lock.iter().any(|e| e.folder == entry.folder) {
                let _ = fs::remove_dir_all(vendor.join(&entry.folder));
            }
        }
        Ok(())
    }
}

fn resolve(
    start: &Path,
    update: bool,
    output: &mut dyn Write,
    diags: &mut DiagBag,
) -> Result<(), String> {
    let snapshot = collect_mvs_snapshot(start, &[], None, diags).ok_or_else(String::new)?;
    let root = snapshot
        .lock_root
        .ok_or("no mo.toml in this folder or a folder above it")?;
    let lock_path = root.join(LOCK_FILE);
    let old = match read_lock(&lock_path) {
        Some(lock) => lock,
        None if update => Vec::new(),
        None => return Err("mo.lock can't be read; run mo deps --update to write it again".into()),
    };
    if snapshot.requirements.is_empty() && !lock_path.exists() {
        return Ok(());
    }
    let vendor = root.join(VENDOR_FOLDER);
    let mut stage = Stage::open(&vendor)?;
    let mut selected = if update { Vec::new() } else { old.clone() };
    let mut downloaded = Vec::<LockEntry>::new();
    for _ in 0..=MO_LIMIT_DEPENDENCIES {
        let staged_vendor = &stage.dir;
        let snapshot = collect_mvs_snapshot(start, &selected, Some(staged_vendor), diags)
            .ok_or_else(String::new)?;
        let targets = aggregate_mvs_targets(&snapshot.requirements);
        if targets.len() as u64 > MO_LIMIT_DEPENDENCIES {
            return Err("the program declares too many dependencies".to_string());
        }
        let complete = targets.iter().all(|target| target.all_fetched);
        let mut converged = complete;
        let mut next = Vec::with_capacity(targets.len());
        for target in targets {
            let previous = select_lock(
                &selected,
                &target.git,
                target.subdir.as_deref(),
                &target.selector,
            );
            let selector = match previous {
                Some(row) if !complete => row.selector.clone(),
                _ => target.selector.clone(),
            };
            if let Some(row) = previous
                && target.all_fetched
                && row.selector == selector
            {
                next.push(row.clone());
                continue;
            }
            converged = false;
            let exact = |entry: &&LockEntry| {
                entry.git == target.git
                    && entry.subdir == target.subdir
                    && entry.selector == selector
            };
            if let Some(row) = downloaded.iter().find(exact) {
                next.push(row.clone());
                continue;
            }
            let recorded = (!update).then(|| old.iter().find(exact)).flatten();
            if let Some(row) = recorded
                && tree_sha256(&vendor.join(&row.folder)).as_ref() == Some(&row.sha256)
            {
                next.push(row.clone());
                continue;
            }
            let entry = fetch(staged_vendor, &target, selector, recorded)?;
            downloaded.push(entry.clone());
            next.push(entry);
        }
        next.sort_by(|a, b| a.folder.cmp(&b.folder));
        if converged {
            if let Some(git) = snapshot.incompatible_git {
                let _ = diags.push(Diagnostic::new(
                    ErrorCode::PackageManifest,
                    Span::NONE,
                    format!("incompatible versions required for git dependency: {git}"),
                ));
                return Err(String::new());
            }
            stage.publish(&vendor, &lock_path, &old, &next)?;
            for entry in next {
                let selector = match entry.selector {
                    GitSelector::Rev(rev) => rev,
                    GitSelector::Version(ver) => ver.to_string(),
                };
                let package = entry
                    .subdir
                    .map_or_else(|| entry.git.clone(), |sub| format!("{} ({sub})", entry.git));
                let _ = writeln!(output, "{package} {selector} {}", entry.commit);
            }
            return Ok(());
        }
        selected = next;
    }
    Err("dependency selection did not converge".to_string())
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
    match resolve(&start, cli.update, output, &mut diags) {
        Ok(()) => 0,
        Err(reason) => {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mo-deps-unit-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create test dir");
        dir
    }

    #[test]
    fn git_command_times_out_and_kills_hung_process_group() {
        let dir = test_temp_dir("git-timeout");
        let started = Instant::now();
        let err = git_with_protocol_timeout(
            &dir,
            false,
            &["-c", "alias.hang=!sleep 30", "hang"],
            Duration::from_millis(200),
        )
        .expect_err("hung git command must time out");
        let elapsed = started.elapsed();
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(
            elapsed < Duration::from_secs(3),
            "timeout must kill hung git promptly (took {elapsed:?})"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stage_open_recovers_interrupted_staging_and_committing_crashes() {
        let dir = test_temp_dir("stage-recover");
        let mo_dir = dir.join(".mo");
        let vendor = mo_dir.join("deps");
        let stage_dir = mo_dir.join("deps-stage");

        fs::create_dir_all(&stage_dir).expect("mkdir abandoned staging");
        fs::write(stage_dir.join(STAGE_STATE_FILE), "staging\n").expect("write staging state");
        fs::write(stage_dir.join("partial.tmp"), "junk").expect("write junk");
        {
            let stage = Stage::open(&vendor).expect("Stage::open must recover staging crash");
            assert!(stage.dir.join(STAGE_STATE_FILE).exists());
            assert!(!stage.dir.join("partial.tmp").exists());
        }
        assert!(!stage_dir.exists());

        fs::create_dir_all(vendor.join("pkg_a")).expect("mkdir vendor pkg_a");
        fs::write(vendor.join("pkg_a").join("ver.txt"), "v2").expect("write v2");
        fs::create_dir_all(vendor.join("pkg_new")).expect("mkdir vendor pkg_new");
        fs::write(vendor.join("pkg_new").join("ver.txt"), "new").expect("write new");
        fs::create_dir_all(stage_dir.join(".backup").join("pkg_a")).expect("mkdir backup pkg_a");
        fs::write(
            stage_dir.join(".backup").join("pkg_a").join("ver.txt"),
            "v1",
        )
        .expect("write backup v1");
        fs::write(stage_dir.join(LOCK_FILE), "uncommitted lock").expect("write staged lock");
        fs::write(
            stage_dir.join(STAGE_STATE_FILE),
            "committing\npkg_a\npkg_new\n",
        )
        .expect("write committing state");
        {
            let _stage = Stage::open(&vendor).expect("Stage::open must roll back mid-commit crash");
            assert_eq!(
                fs::read_to_string(vendor.join("pkg_a").join("ver.txt")).expect("read restored"),
                "v1"
            );
            assert!(
                !vendor.join("pkg_new").exists(),
                "uncommitted new vendor dir must be removed on rollback"
            );
        }

        fs::write(vendor.join("pkg_a").join("ver.txt"), "v2").expect("write committed v2");
        fs::create_dir_all(stage_dir.join(".backup").join("pkg_a")).expect("mkdir post backup");
        fs::write(
            stage_dir.join(".backup").join("pkg_a").join("ver.txt"),
            "v1",
        )
        .expect("write post backup v1");
        fs::write(stage_dir.join(STAGE_STATE_FILE), "committing\npkg_a\n")
            .expect("write post-commit state");
        {
            let _stage =
                Stage::open(&vendor).expect("Stage::open must preserve committed post-lock crash");
            assert_eq!(
                fs::read_to_string(vendor.join("pkg_a").join("ver.txt")).expect("read committed"),
                "v2"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
