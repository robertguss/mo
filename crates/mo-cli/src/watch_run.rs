use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime};

use mo_def::limits::MO_LIMIT_WATCH_POLL_US;

use crate::cli::Cli;
use crate::fs_util::bytes_to_path;
use crate::identity::executable_path;

const MAX_WATCH_DEPTH: usize = 8;
const MAX_WATCH_FILES: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    path: PathBuf,
    modified: Option<SystemTime>,
    len: u64,
}

fn scan_dir(dir: &Path, depth: usize, out: &mut Vec<FileStamp>) {
    if depth > MAX_WATCH_DEPTH || out.len() >= MAX_WATCH_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_WATCH_FILES {
            break;
        }
        let path = entry.path();
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if matches!(
            name_str,
            ".git" | "target" | "build" | ".mo" | "node_modules"
        ) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            scan_dir(&path, depth + 1, out);
        } else if ft.is_file()
            && (name_str.ends_with(".mo") || name_str == "mo.toml")
            && let Ok(meta) = entry.metadata()
        {
            out.push(FileStamp {
                path,
                modified: meta.modified().ok(),
                len: meta.len(),
            });
        }
    }
}

fn snapshot_roots(roots: &[PathBuf]) -> Vec<FileStamp> {
    let mut out = Vec::new();
    for root in roots {
        if root.is_dir() {
            scan_dir(root, 0, &mut out);
        } else if let Ok(meta) = fs::metadata(root) {
            out.push(FileStamp {
                path: root.clone(),
                modified: meta.modified().ok(),
                len: meta.len(),
            });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out.dedup_by(|a, b| a.path == b.path);
    out
}

fn add_manifest_path_deps(start_dir: &Path, roots: &mut Vec<PathBuf>) {
    let mut cur = start_dir
        .canonicalize()
        .unwrap_or_else(|_| start_dir.to_path_buf());
    loop {
        let manifest = cur.join("mo.toml");
        if let Ok(text) = fs::read_to_string(&manifest) {
            roots.push(cur.clone());
            for line in text.lines() {
                let mut rest = line.trim();
                if rest.starts_with('#') {
                    continue;
                }
                while let Some(pos) = rest.find("path") {
                    rest = &rest[pos + 4..];
                    let trimmed = rest.trim_start();
                    if let Some(after_eq) = trimmed.strip_prefix('=') {
                        let after_eq = after_eq.trim_start();
                        if let Some(after_q) = after_eq.strip_prefix('"')
                            && let Some(end_q) = after_q.find('"')
                        {
                            let rel = &after_q[..end_q];
                            if !rel.is_empty() {
                                roots.push(cur.join(rel));
                            }
                            rest = &after_q[end_q + 1..];
                        }
                    }
                }
            }
            break;
        }
        if !cur.pop() {
            break;
        }
    }
}

fn watch_roots(cli: &Cli) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(entry_raw) = cli.files.first() {
        let entry = bytes_to_path(entry_raw).into_owned();
        let base = if let Some(parent) = entry.parent()
            && !parent.as_os_str().is_empty()
        {
            parent.to_path_buf()
        } else {
            PathBuf::from(".")
        };
        add_manifest_path_deps(&base, &mut roots);
        roots.push(base);
    }
    if let Some(lib_raw) = cli.library.as_deref() {
        roots.push(bytes_to_path(lib_raw).into_owned());
    }
    roots
}

fn child_args_without_watch(trailing_user_args: usize) -> Vec<OsString> {
    let raw: Vec<OsString> = std::env::args_os().skip(1).collect();
    let cli_boundary = raw.len().saturating_sub(trailing_user_args);
    let mut args = Vec::with_capacity(raw.len());
    let mut after_sep = false;
    for (idx, arg) in raw.into_iter().enumerate() {
        if idx >= cli_boundary {
            args.push(arg);
            continue;
        }
        if !after_sep && arg == "--" {
            after_sep = true;
            args.push(arg);
            continue;
        }
        if !after_sep && arg == "--watch" {
            continue;
        }
        args.push(arg);
    }
    args
}

fn stop_child(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(child.id())
        && let Some(pid) = rustix::process::Pid::from_raw(pid)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::TERM);
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        for _ in 0..20 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub fn run_watch(cli: &Cli, _output: &mut dyn Write, errors: &mut dyn Write) -> i32 {
    #[cfg(unix)]
    {
        mo_service::listener::signals::reset_signal();
        if let Err(e) = mo_service::listener::signals::install_signal_handlers() {
            let _ = writeln!(
                errors,
                "mo run --watch: could not install signal handler: {e}"
            );
            let _ = errors.flush();
            return 1;
        }
    }
    let exe = executable_path()
        .map(|b| bytes_to_path(&b).into_owned())
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from("mo"));
    let args = child_args_without_watch(cli.arguments.len());
    let roots = watch_roots(cli);
    let poll = Duration::from_micros(MO_LIMIT_WATCH_POLL_US);
    let mut last_snap = snapshot_roots(&roots);

    loop {
        let mut cmd = Command::new(&exe);
        cmd.args(&args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = writeln!(errors, "mo run --watch: could not start child: {e}");
                let _ = errors.flush();
                return 1;
            }
        };

        let mut running = true;
        loop {
            #[cfg(unix)]
            if mo_service::listener::signals::is_signalled() {
                if running {
                    stop_child(&mut child);
                }
                return 0;
            }
            if running && matches!(child.try_wait(), Ok(Some(_))) {
                running = false;
            }
            thread::sleep(poll);
            let next_snap = snapshot_roots(&roots);
            if next_snap != last_snap {
                last_snap = next_snap;
                if running {
                    stop_child(&mut child);
                }
                let _ = writeln!(errors, "mo run: change detected, restarting...");
                let _ = errors.flush();
                break;
            }
        }
    }
}
